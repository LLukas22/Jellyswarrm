//! Device metadata parsing and matching without authentication or storage access.
use regex::Regex;
use std::sync::LazyLock;

#[derive(Debug, Clone)]
pub(crate) struct Device {
    pub(crate) client: String,
    pub(crate) device: String,
    pub(crate) device_id: String,
    pub(crate) version: String,
}

pub(crate) fn normalize_device(value: &str) -> String {
    value.trim().to_lowercase().replace("+", " ")
}

impl Device {
    pub(crate) fn has_known_device_id(device_id: &str) -> bool {
        !device_id.is_empty()
            && device_id != "unknown-device-id"
            && device_id != "unknown device id"
            && device_id != "unknown"
            && device_id != "n/a"
    }

    pub(crate) fn from_useragent(user_agent: &str) -> Self {
        let (client, version, device) = Self::parse_user_agent(user_agent);
        Device {
            client,
            device,
            device_id: "unknown-device-id".to_string(),
            version,
        }
    }

    /// Client, version and device of `Client/Version` or `Client/Version (Details)`.
    fn parse_user_agent(user_agent: &str) -> (String, String, String) {
        static DETAILED: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"^([^/]+)/([^\s\(]+)\s*\(([^)]+)\)").expect("valid"));
        static PLAIN: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"^([^/]+)/([^\s]+)").expect("valid"));

        let user_agent = user_agent.trim();
        if let Some((_, [client, version, details])) =
            DETAILED.captures(user_agent).map(|found| found.extract())
        {
            return (
                client.into(),
                version.into(),
                Self::platform(details).into(),
            );
        }
        if let Some((_, [client, version])) =
            PLAIN.captures(user_agent).map(|found| found.extract())
        {
            return (client.into(), version.into(), "Unknown".into());
        }
        (user_agent.into(), "0.0.0".into(), "Unknown".into())
    }

    fn platform(details: &str) -> &str {
        // Android names Linux too.
        [
            ("Windows", "Windows"),
            ("Mac", "macOS"),
            ("Darwin", "macOS"),
            ("Android", "Android"),
            ("Linux", "Linux"),
            ("iPhone", "iOS"),
            ("iPad", "iOS"),
            ("iOS", "iOS"),
        ]
        .into_iter()
        .find_map(|(name, platform)| details.contains(name).then_some(platform))
        .unwrap_or(details)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placeholder_device_ids_are_not_known_identifiers() {
        for id in [
            "",
            "unknown-device-id",
            "unknown",
            "n/a",
            "Unknown Device id",
            " UNKNOWN+DEVICE+ID ",
        ] {
            assert!(!Device::has_known_device_id(&normalize_device(id)), "{id}");
        }
        assert!(Device::has_known_device_id("kodi-device"));
    }
}
