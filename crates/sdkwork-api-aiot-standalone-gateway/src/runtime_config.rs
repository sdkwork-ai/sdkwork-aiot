use std::net::SocketAddr;
use url::Url;

const ENVIRONMENT_ENV: &str = "SDKWORK_AIOT_ENVIRONMENT";
const SHARED_ENVIRONMENT_ENV: &str = "SDKWORK_ENVIRONMENT";
const BIND_ENV: &str = "SDKWORK_AIOT_APPLICATION_PUBLIC_INGRESS_BIND";
const REDIS_URL_ENV: &str = "SDKWORK_WEB_FRAMEWORK_REDIS_URL";
const REDIS_PASSWORD_FILE_ENV: &str = "SDKWORK_WEB_FRAMEWORK_REDIS_PASSWORD_FILE";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LifecycleEnvironment {
    Development,
    Test,
    Production,
}

impl LifecycleEnvironment {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Development => "development",
            Self::Test => "test",
            Self::Production => "production",
        }
    }

    pub fn is_production(self) -> bool {
        self == Self::Production
    }

    fn parse(value: &str) -> Result<Self, String> {
        match value.trim().to_ascii_lowercase().as_str() {
            "dev" | "development" => Ok(Self::Development),
            "test" | "testing" | "demo" => Ok(Self::Test),
            "staging" | "prod" | "production" => Ok(Self::Production),
            other => Err(format!(
                "{ENVIRONMENT_ENV} must select a supported lifecycle environment, got {other:?}"
            )),
        }
    }
}

pub struct GatewayRuntimeConfig {
    pub bind: SocketAddr,
    pub environment: LifecycleEnvironment,
    pub redis_url: Option<String>,
}

impl GatewayRuntimeConfig {
    pub fn from_env() -> Result<Self, String> {
        Self::from_sources(
            |key| std::env::var(key).ok(),
            |path| {
                std::fs::read_to_string(path)
                    .map_err(|error| format!("read {REDIS_PASSWORD_FILE_ENV} failed: {error}"))
            },
        )
    }

    fn from_sources<L, R>(lookup: L, read_secret: R) -> Result<Self, String>
    where
        L: Fn(&str) -> Option<String>,
        R: Fn(&str) -> Result<String, String>,
    {
        let environment = LifecycleEnvironment::parse(&required_value(&lookup, ENVIRONMENT_ENV)?)?;
        let shared_environment =
            LifecycleEnvironment::parse(&required_value(&lookup, SHARED_ENVIRONMENT_ENV)?)?;
        if environment != shared_environment {
            return Err(format!(
                "{ENVIRONMENT_ENV} and {SHARED_ENVIRONMENT_ENV} must select the same lifecycle environment"
            ));
        }
        let bind = required_value(&lookup, BIND_ENV)?
            .parse::<SocketAddr>()
            .map_err(|error| format!("{BIND_ENV} is invalid: {error}"))?;
        let redis_url = redis_url(&lookup, &read_secret, environment)?;
        Ok(Self {
            bind,
            environment,
            redis_url,
        })
    }
}

fn redis_url<L, R>(
    lookup: &L,
    read_secret: &R,
    environment: LifecycleEnvironment,
) -> Result<Option<String>, String>
where
    L: Fn(&str) -> Option<String>,
    R: Fn(&str) -> Result<String, String>,
{
    let Some(value) = optional_value(lookup, REDIS_URL_ENV) else {
        if environment.is_production() {
            return Err(format!(
                "production-like AIoT gateway requires {REDIS_URL_ENV} for distributed rate limiting, idempotency, and admission control"
            ));
        }
        return Ok(None);
    };
    let mut url =
        Url::parse(&value).map_err(|error| format!("{REDIS_URL_ENV} is invalid: {error}"))?;
    if !matches!(url.scheme(), "redis" | "rediss") || url.host_str().is_none() {
        return Err(format!(
            "{REDIS_URL_ENV} must use redis or rediss with a host"
        ));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(format!(
            "{REDIS_URL_ENV} must not contain a query or fragment"
        ));
    }
    if let Some(path) = optional_value(lookup, REDIS_PASSWORD_FILE_ENV) {
        let password = read_secret(&path)?;
        let password = password.trim_end_matches(['\r', '\n']);
        if password.trim().is_empty() {
            return Err(format!(
                "{REDIS_PASSWORD_FILE_ENV} resolved to an empty secret"
            ));
        }
        url.set_password(Some(password))
            .map_err(|_| format!("{REDIS_PASSWORD_FILE_ENV} cannot be encoded in a Redis URL"))?;
    }
    Ok(Some(url.to_string()))
}

fn required_value<L>(lookup: &L, key: &str) -> Result<String, String>
where
    L: Fn(&str) -> Option<String>,
{
    optional_value(lookup, key).ok_or_else(|| format!("{key} is required"))
}

fn optional_value<L>(lookup: &L, key: &str) -> Option<String>
where
    L: Fn(&str) -> Option<String>,
{
    lookup(key)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn base_environment(environment: &str) -> BTreeMap<String, String> {
        BTreeMap::from([
            (ENVIRONMENT_ENV.to_owned(), environment.to_owned()),
            (SHARED_ENVIRONMENT_ENV.to_owned(), environment.to_owned()),
            (BIND_ENV.to_owned(), "127.0.0.1:3900".to_owned()),
        ])
    }

    fn parse(values: &BTreeMap<String, String>) -> Result<GatewayRuntimeConfig, String> {
        GatewayRuntimeConfig::from_sources(
            |key| values.get(key).cloned(),
            |_| Err("unexpected secret read".to_owned()),
        )
    }

    #[test]
    fn development_does_not_require_redis() {
        let config = parse(&base_environment("development")).expect("development config");
        assert_eq!(config.bind.port(), 3900);
        assert!(config.redis_url.is_none());
    }

    #[test]
    fn production_requires_redis() {
        let error = parse(&base_environment("production"))
            .err()
            .expect("production must fail closed");
        assert!(error.contains(REDIS_URL_ENV));
    }

    #[test]
    fn rejects_environment_projection_drift() {
        let mut values = base_environment("development");
        values.insert(SHARED_ENVIRONMENT_ENV.to_owned(), "production".to_owned());
        let error = parse(&values).err().expect("projection drift must fail");
        assert!(error.contains("same lifecycle"));
    }

    #[test]
    fn redis_password_file_overrides_url_password() {
        let mut values = base_environment("production");
        values.insert(
            REDIS_URL_ENV.to_owned(),
            "redis://user:old@redis.example.com/2".to_owned(),
        );
        values.insert(
            REDIS_PASSWORD_FILE_ENV.to_owned(),
            "/run/secrets/redis".to_owned(),
        );
        let config = GatewayRuntimeConfig::from_sources(
            |key| values.get(key).cloned(),
            |path| {
                assert_eq!(path, "/run/secrets/redis");
                Ok("file-secret\r\n".to_owned())
            },
        )
        .expect("production config");
        let url = config.redis_url.expect("Redis URL");
        assert!(url.contains("file-secret"));
        assert!(!url.contains("old"));
    }

    #[test]
    fn rejects_non_redis_url() {
        let mut values = base_environment("production");
        values.insert(
            REDIS_URL_ENV.to_owned(),
            "https://redis.example.com".to_owned(),
        );
        let error = parse(&values).err().expect("non-redis URL must fail");
        assert!(error.contains("redis or rediss"));
    }
}
