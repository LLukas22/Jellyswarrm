//! Per-request store data: the WASI contexts, the sandbox, and the
//! `jellyswarrm:plugin/host` calls, answered by the plugin's [`Host`].
use std::{future::Future, sync::Arc};

use jellyswarrm_plugin_api::{Caller, CredentialKind, Host, SecretRevision};
use wasmtime::{component::ResourceTable, StoreLimits};
use wasmtime_wasi::{WasiCtx, WasiCtxView, WasiView};
use wasmtime_wasi_http::{
    Error as HttpError, RequestOptions, WasiBody, WasiHttpCtx, WasiHttpCtxView, WasiHttpHooks,
    WasiHttpView,
};

use crate::{
    bindings::jellyswarrm::plugin::{host, types},
    Policy,
};

pub(crate) struct State {
    pub(crate) wasi: WasiCtx,
    pub(crate) http: WasiHttpCtx,
    pub(crate) table: ResourceTable,
    pub(crate) hooks: AllowList,
    pub(crate) limits: StoreLimits,
    pub(crate) host: Arc<dyn Host>,
    /// The request's signed-in user; secret calls are bound to it.
    pub(crate) caller: Option<Caller>,
    /// For the plugin's log lines.
    pub(crate) plugin_id: Arc<str>,
}

impl WasiView for State {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView {
            ctx: &mut self.wasi,
            table: &mut self.table,
        }
    }
}

impl WasiHttpView for State {
    fn http(&mut self) -> WasiHttpCtxView<'_> {
        WasiHttpCtxView {
            ctx: &mut self.http,
            table: &mut self.table,
            hooks: &mut self.hooks,
        }
    }
}

impl types::Host for State {}

impl State {
    fn caller(&self) -> Result<&Caller, String> {
        self.caller
            .as_ref()
            .ok_or_else(|| "no signed-in user for this request".to_owned())
    }
}

impl host::Host for State {
    async fn log(&mut self, level: host::Level, message: String) {
        let plugin = &*self.plugin_id;
        match level {
            host::Level::Error => tracing::error!(plugin, "{message}"),
            host::Level::Warn => tracing::warn!(plugin, "{message}"),
            host::Level::Info => tracing::info!(plugin, "{message}"),
            host::Level::Debug => tracing::debug!(plugin, "{message}"),
        }
    }

    async fn current_caller(&mut self) -> Option<types::Caller> {
        self.caller.clone().map(|caller| types::Caller {
            user_id: caller.user_id,
            user_name: caller.user_name,
            credential: match caller.credential {
                CredentialKind::Login => types::Credential::Login,
                // A kind the WIT interface doesn't name yet gets the weaker one.
                _ => types::Credential::ReadOnlyApiKey,
            },
        })
    }

    async fn settings(&mut self) -> Option<String> {
        self.host.settings().map(ToString::to_string)
    }

    async fn server_name(&mut self) -> String {
        self.host.server_name().await
    }

    async fn url_prefix(&mut self) -> Option<String> {
        self.host.url_prefix().map(str::to_owned)
    }

    async fn user_secret(&mut self, key: String) -> Result<Option<types::Secret>, String> {
        let caller = self.caller()?;
        let secret = self
            .host
            .user_secret(caller, &key)
            .await
            .map_err(|error| error.to_string())?;
        Ok(secret.map(|secret| types::Secret {
            value: secret.value,
            revision: secret.revision.as_str().to_owned(),
        }))
    }

    async fn take_user_secret(&mut self, key: String) -> Result<Option<types::Secret>, String> {
        let caller = self.caller()?;
        let secret = self
            .host
            .take_user_secret(caller, &key)
            .await
            .map_err(|error| error.to_string())?;
        Ok(secret.map(|secret| types::Secret {
            value: secret.value,
            revision: secret.revision.as_str().to_owned(),
        }))
    }

    async fn set_user_secret(&mut self, key: String, value: String) -> Result<(), String> {
        let caller = self.caller()?;
        self.host
            .set_user_secret(caller, &key, &value)
            .await
            .map_err(|error| error.to_string())
    }

    async fn replace_user_secret(
        &mut self,
        key: String,
        revision: String,
        value: Option<String>,
    ) -> Result<bool, String> {
        let caller = self.caller()?;
        self.host
            .replace_user_secret(
                caller,
                &key,
                &SecretRevision::new(revision),
                value.as_deref(),
            )
            .await
            .map_err(|error| error.to_string())
    }
}

/// Outgoing requests go out only to the policy's allowed hosts.
pub(crate) struct AllowList(pub(crate) Arc<Policy>);

impl AllowList {
    fn allows(&self, uri: &hyper::Uri) -> bool {
        let Some(authority) = uri.authority() else {
            return false;
        };
        self.0.allowed_hosts.iter().any(|allowed| {
            allowed.eq_ignore_ascii_case(authority.as_str())
                || (!allowed.contains(':') && allowed.eq_ignore_ascii_case(authority.host()))
        })
    }
}

type IoFuture = Box<dyn Future<Output = Result<(), HttpError>> + Send>;

impl WasiHttpHooks for AllowList {
    fn send_request(
        &mut self,
        request: hyper::Request<WasiBody>,
        options: Option<RequestOptions>,
        _fut: IoFuture,
    ) -> Box<dyn Future<Output = Result<(hyper::Response<WasiBody>, IoFuture), HttpError>> + Send>
    {
        if !self.allows(request.uri()) {
            // Host only: the full URI can carry credentials.
            tracing::warn!(
                host = request.uri().host().unwrap_or_default(),
                "Plugin request to a host outside its allowlist"
            );
            return Box::new(async { Err(HttpError::HttpRequestDenied) });
        }
        Box::new(async move {
            use http_body_util::BodyExt;
            let (response, io) = wasmtime_wasi_http::default_send_request(request, options).await?;
            Ok((
                response.map(BodyExt::boxed_unsync),
                Box::new(io) as IoFuture,
            ))
        })
    }
}
