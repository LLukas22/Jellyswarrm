//! Walk JSON recursively and apply field analyzers or request/response transformations.
use anyhow::Result;
use async_trait::async_trait;
use serde_json::{Map, Value};
use std::{boxed::Box, sync::Arc};

#[derive(Debug, Clone, PartialEq, Eq)]
/// Context provided to the processor/analyzer for each JSON field. Paths and
/// the parent projection are shared between the fields of one object rather
/// than copied for each, which dominated translating large listings.
pub(crate) struct JsonProcessingContext {
    pub(crate) path: Arc<str>,
    pub(crate) key: String,
    pub(crate) parent_path: Arc<str>,
    pub(crate) depth: usize,
    pub(crate) is_array_item: bool,
    pub(crate) parent_object: Option<Arc<Map<String, Value>>>, // Access to parent for conditional logic
}

fn field_path(parent_path: &str, key: &str) -> Arc<str> {
    if parent_path.is_empty() {
        Arc::from(key)
    } else {
        Arc::from(format!("{parent_path}.{key}"))
    }
}

#[derive(Debug)]
/// Result of processing a single JSON field
pub(crate) struct JsonProcessingResult {
    pub(crate) new_key: Option<String>,
    pub(crate) modified: bool,
    pub(crate) errors: Vec<anyhow::Error>,
}

impl JsonProcessingResult {
    pub(crate) fn new() -> Self {
        Self {
            new_key: None,
            modified: false,
            errors: Vec::new(),
        }
    }

    pub(crate) fn rename_key(mut self, new_key: String) -> Self {
        self.new_key = Some(new_key);
        self.modified = true;
        self
    }

    pub(crate) fn mark_modified(mut self) -> Self {
        self.modified = true;
        self
    }

    pub(crate) fn add_cause(mut self, error: anyhow::Error) -> Self {
        self.errors.push(error);
        self
    }
}

/// Retain every field failure. The standard error chain exposes the first
/// cause; callers needing all failures can inspect `causes` without parsing text.
#[derive(Debug)]
pub(crate) struct ProcessingErrors {
    pub(crate) causes: Vec<anyhow::Error>,
}

impl std::fmt::Display for ProcessingErrors {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Encountered {} error(s) during processing:",
            self.causes.len()
        )?;
        for cause in &self.causes {
            write!(f, "\n- {cause}")?;
        }
        Ok(())
    }
}

impl std::error::Error for ProcessingErrors {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.causes.first().map(|cause| cause.as_ref() as _)
    }
}

/// Inspect all aggregated field failures, including nested aggregates and
/// context wrappers. `Error::source` alone only visits the first sibling.
impl ProcessingErrors {
    pub(crate) fn contains_cause<E: std::error::Error + 'static>(
        error: &(dyn std::error::Error + 'static),
    ) -> bool {
        Self::any_cause::<E>(error, &|_| true)
    }

    /// Whether any cause of type `E` satisfies `matches`.
    pub(crate) fn any_cause<E: std::error::Error + 'static>(
        error: &(dyn std::error::Error + 'static),
        matches: &dyn Fn(&E) -> bool,
    ) -> bool {
        if error.downcast_ref::<E>().is_some_and(matches) {
            return true;
        }
        if let Some(errors) = error.downcast_ref::<ProcessingErrors>() {
            return errors
                .causes
                .iter()
                .any(|cause| Self::any_cause(cause.as_ref(), matches));
        }
        error
            .source()
            .is_some_and(|source| Self::any_cause(source, matches))
    }
}

#[derive(Debug)]
pub(crate) struct ProcessingResponse {
    pub(crate) was_modified: bool,
}

#[async_trait]
pub(crate) trait JsonProcessor<C>: Send + Sync {
    async fn process(
        &self,
        json_context: &JsonProcessingContext,
        value: &mut Value,
        context: &C,
    ) -> JsonProcessingResult;
}

#[async_trait]
/// Read-only counterpart of JsonProcessor, under the same traversal contract.
pub(crate) trait JsonAnalyzer<C, A>: Send + Sync {
    async fn analyze(
        &self,
        json_context: &JsonProcessingContext,
        value: &Value,
        context: &C,
        accumulator: &mut A,
    ) -> Result<()>;
}

#[allow(clippy::too_many_arguments)]
async fn _process_json<'a, P, C>(
    map: &'a mut Map<String, Value>,
    processor: &'a P,
    context: &'a C,
    parent_path: &'a Arc<str>,
    depth: usize,
    parent_object: Option<&'a Arc<Map<String, Value>>>,
    errors: &'a mut Vec<anyhow::Error>,
) -> Result<bool>
where
    P: JsonProcessor<C> + Send + Sync,
    C: Send + Sync,
{
    let mut was_modified = false;
    // Taken from the original fields, before any of them is processed.
    let own_context = parent_context_object(map).map(Arc::new);
    let parent_context_object = own_context.as_ref().or(parent_object);
    let mut renames = Vec::new();

    for (key, val) in map.iter_mut() {
        let current_path = field_path(parent_path, key);

        // Process nested structures
        match val {
            Value::Object(nested) => {
                was_modified |= Box::pin(_process_json(
                    nested,
                    processor,
                    context,
                    &current_path,
                    depth + 1,
                    parent_context_object,
                    errors,
                ))
                .await?;
            }
            Value::Array(_) => {
                was_modified |= Box::pin(_process_array_items(
                    val,
                    processor,
                    context,
                    &current_path,
                    depth + 1,
                    parent_context_object,
                    errors,
                ))
                .await?;
            }
            _ => {}
        }

        // Process current field
        let json_context = JsonProcessingContext {
            path: current_path,
            key: key.clone(),
            parent_path: Arc::clone(parent_path),
            depth,
            is_array_item: false,
            parent_object: parent_context_object.cloned(),
        };
        let result = processor.process(&json_context, val, context).await;
        errors.extend(result.errors);
        was_modified |= result.modified;
        if let Some(new_key) = result.new_key {
            was_modified = true;
            renames.push((json_context.key, new_key));
        }
    }

    // Renaming is rare (maps keyed by media ID), so the map is changed in
    // place rather than rebuilt for every object.
    for (old_key, new_key) in renames {
        if let Some(value) = map.remove(&old_key) {
            map.insert(new_key, value);
        }
    }

    Ok(was_modified)
}

fn parent_context_object(map: &Map<String, Value>) -> Option<Map<String, Value>> {
    let mut context = Map::new();

    if let Some((key, value)) = map
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case("CollectionType"))
    {
        context.insert(key.clone(), value.clone());
    }

    if let Some((_, value)) = map.iter().find(|(key, _)| key.eq_ignore_ascii_case("Type")) {
        context.insert("Type".to_string(), value.clone());
    }
    (!context.is_empty()).then_some(context)
}

async fn _process_array_items<'a, P, C>(
    value: &'a mut Value,
    processor: &'a P,
    context: &'a C,
    parent_path: &'a Arc<str>,
    depth: usize,
    parent_object: Option<&'a Arc<Map<String, Value>>>,
    errors: &'a mut Vec<anyhow::Error>,
) -> Result<bool>
where
    P: JsonProcessor<C> + Send + Sync,
    C: Send + Sync,
{
    let mut was_modified = false;

    let Value::Array(arr) = value else {
        return Ok(false);
    };

    for (index, item) in arr.iter_mut().enumerate() {
        let array_path: Arc<str> = Arc::from(format!("{parent_path}[{index}]"));

        match item {
            Value::Object(map) => {
                was_modified |= Box::pin(_process_json(
                    map,
                    processor,
                    context,
                    &array_path,
                    depth,
                    parent_object,
                    errors,
                ))
                .await?;
                continue;
            }
            Value::Array(_) => {
                was_modified |= Box::pin(_process_array_items(
                    item,
                    processor,
                    context,
                    &array_path,
                    depth + 1,
                    parent_object,
                    errors,
                ))
                .await?;
                continue;
            }
            _ => {}
        }

        let json_context = JsonProcessingContext {
            path: array_path,
            key: index.to_string(),
            parent_path: Arc::clone(parent_path),
            depth,
            is_array_item: true,
            parent_object: parent_object.cloned(),
        };

        let result = processor.process(&json_context, item, context).await;
        errors.extend(result.errors);
        was_modified |= result.modified;
    }

    Ok(was_modified)
}

/// Mutate in place, returning metadata only. Both visitors walk object fields
/// post-order (including container-valued fields), and scalar array elements.
/// Container array elements are traversed, not separately visited. Root arrays
/// and arbitrarily nested arrays use the same rule. Root fields have depth 0;
/// entering an object/array adds one level except array-contained object fields,
/// whose depth is the array element's depth. Parent context is the nearest
/// original Type/CollectionType projection, never partially transformed data.
/// Errors retain their causes; mutation may be partial on failure/cancellation.
pub(crate) async fn process_json<P, C>(
    data: &mut Value,
    processor: &P,
    context: &C,
) -> Result<ProcessingResponse>
where
    P: JsonProcessor<C> + Send + Sync,
    C: Send + Sync,
{
    let mut errors = Vec::new();

    let root: Arc<str> = Arc::from("");
    let was_modified = match data {
        Value::Object(map) => {
            _process_json(map, processor, context, &root, 0, None, &mut errors).await?
        }
        Value::Array(_) => {
            _process_array_items(data, processor, context, &root, 0, None, &mut errors).await?
        }
        _ => false,
    };

    if errors.is_empty() {
        Ok(ProcessingResponse { was_modified })
    } else {
        Err(ProcessingErrors { causes: errors }.into())
    }
}

#[allow(clippy::too_many_arguments)]
async fn _analyze_json<'a, A, C, Acc>(
    value: &'a Value,
    analyzer: &'a A,
    context: &'a C,
    accumulator: &'a mut Acc,
    parent_path: &'a Arc<str>,
    depth: usize,
    parent_object: Option<&'a Arc<Map<String, Value>>>,
    errors: &'a mut Vec<anyhow::Error>,
) -> Result<()>
where
    A: JsonAnalyzer<C, Acc> + Send + Sync,
    C: Send + Sync,
    Acc: Send + Sync,
{
    if let Value::Object(map) = value {
        let own_context = parent_context_object(map).map(Arc::new);
        let parent_context = own_context.as_ref().or(parent_object);
        for (key, val) in map.iter() {
            let current_path = field_path(parent_path, key);

            // Recursively analyze nested structures
            match val {
                Value::Object(_) => {
                    Box::pin(_analyze_json(
                        val,
                        analyzer,
                        context,
                        accumulator,
                        &current_path,
                        depth + 1,
                        parent_context,
                        errors,
                    ))
                    .await?;
                }
                Value::Array(_) => {
                    Box::pin(_analyze_array(
                        val,
                        analyzer,
                        context,
                        accumulator,
                        &current_path,
                        depth + 1,
                        parent_context,
                        errors,
                    ))
                    .await?;
                }
                _ => {}
            }
            let json_context = JsonProcessingContext {
                path: current_path,
                key: key.clone(),
                parent_path: Arc::clone(parent_path),
                depth,
                is_array_item: false,
                parent_object: parent_context.cloned(),
            };
            if let Err(error) = analyzer
                .analyze(&json_context, val, context, accumulator)
                .await
            {
                errors.push(error);
            }
        }
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn _analyze_array<A, C, Acc>(
    value: &Value,
    analyzer: &A,
    context: &C,
    accumulator: &mut Acc,
    parent_path: &Arc<str>,
    depth: usize,
    parent_object: Option<&Arc<Map<String, Value>>>,
    errors: &mut Vec<anyhow::Error>,
) -> Result<()>
where
    A: JsonAnalyzer<C, Acc> + Send + Sync,
    C: Send + Sync,
    Acc: Send + Sync,
{
    let Value::Array(items) = value else {
        return Ok(());
    };
    for (index, item) in items.iter().enumerate() {
        let path: Arc<str> = Arc::from(format!("{parent_path}[{index}]"));
        match item {
            Value::Object(_) => {
                Box::pin(_analyze_json(
                    item,
                    analyzer,
                    context,
                    accumulator,
                    &path,
                    depth,
                    parent_object,
                    errors,
                ))
                .await?
            }
            Value::Array(_) => {
                Box::pin(_analyze_array(
                    item,
                    analyzer,
                    context,
                    accumulator,
                    &path,
                    depth + 1,
                    parent_object,
                    errors,
                ))
                .await?
            }
            _ => {
                let field = JsonProcessingContext {
                    path,
                    key: index.to_string(),
                    parent_path: Arc::clone(parent_path),
                    depth,
                    is_array_item: true,
                    parent_object: parent_object.cloned(),
                };
                if let Err(error) = analyzer.analyze(&field, item, context, accumulator).await {
                    errors.push(error);
                }
            }
        }
    }
    Ok(())
}

/// Analyze a JSON Value using the provided JsonAnalyzer and context, accumulates the results into the provided accumulator.
pub(crate) async fn analyze_json<A, C, Acc>(
    data: &Value,
    analyzer: &A,
    context: &C,
    mut accumulator: Acc,
) -> Result<Acc>
where
    A: JsonAnalyzer<C, Acc> + Send + Sync,
    C: Send + Sync,
    Acc: Send + Sync,
{
    let mut errors = Vec::new();
    let root: Arc<str> = Arc::from("");

    if let Value::Object(_) = data {
        _analyze_json(
            data,
            analyzer,
            context,
            &mut accumulator,
            &root,
            0,
            None,
            &mut errors,
        )
        .await?;
    } else if data.is_array() {
        _analyze_array(
            data,
            analyzer,
            context,
            &mut accumulator,
            &root,
            0,
            None,
            &mut errors,
        )
        .await?;
    }

    if errors.is_empty() {
        Ok(accumulator)
    } else {
        Err(ProcessingErrors { causes: errors }.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    struct Record(Mutex<Vec<JsonProcessingContext>>);
    #[async_trait]
    impl JsonProcessor<()> for Record {
        async fn process(
            &self,
            field: &JsonProcessingContext,
            _: &mut Value,
            _: &(),
        ) -> JsonProcessingResult {
            self.0.lock().unwrap().push(field.clone());
            JsonProcessingResult::new()
        }
    }
    #[async_trait]
    impl JsonAnalyzer<(), Vec<JsonProcessingContext>> for Record {
        async fn analyze(
            &self,
            field: &JsonProcessingContext,
            _: &Value,
            _: &(),
            seen: &mut Vec<JsonProcessingContext>,
        ) -> Result<()> {
            seen.push(field.clone());
            Ok(())
        }
    }

    #[tokio::test]
    async fn analyzers_and_transformers_share_order_context_and_nested_array_contract() {
        for payload in [
            serde_json::json!({"Type":"Playlist", "Items":[{"Id":"first", "Children":[["nested"]]}, ["scalar"]]}),
            serde_json::json!([[{"Type":"Movie", "Id":"second"}], ["third", ["fourth"]]]),
            serde_json::json!("root scalar"),
        ] {
            let recorder = Record(Mutex::new(Vec::new()));
            let analyzed = analyze_json(&payload, &recorder, &(), Vec::new())
                .await
                .unwrap();
            let mut transformed = payload.clone();
            assert!(
                !process_json(&mut transformed, &recorder, &())
                    .await
                    .unwrap()
                    .was_modified
            );
            assert_eq!(transformed, payload);
            assert_eq!(*recorder.0.lock().unwrap(), analyzed);
            if payload.is_array() {
                assert!(analyzed.iter().any(|field| &*field.path == "[1][1][0]"));
            }
        }
    }

    struct FailingAnalyzer;
    #[async_trait]
    impl JsonAnalyzer<(), ()> for FailingAnalyzer {
        async fn analyze(
            &self,
            _: &JsonProcessingContext,
            _: &Value,
            _: &(),
            _: &mut (),
        ) -> Result<()> {
            Err(std::io::Error::other("original cause").into())
        }
    }

    #[tokio::test]
    async fn analysis_preserves_all_error_causes_without_string_flattening() {
        let error = analyze_json(&serde_json::json!([1, 2]), &FailingAnalyzer, &(), ())
            .await
            .unwrap_err();
        let causes = &error.downcast_ref::<ProcessingErrors>().unwrap().causes;
        assert_eq!(causes.len(), 2);
        assert!(causes.iter().all(|cause| cause.is::<std::io::Error>()));
    }
}
