mod runtime_config;

use runtime_config::GatewayRuntimeConfig;
use sdkwork_api_aiot_assembly::assemble_api_router_with_database_host_and_pool;
use sdkwork_iam_web_adapter::{
    build_web_framework_builder, iam_web_request_context_resolver_from_database_pool_for_audiences,
    IamAuditEmitter, IamSecurityEventEmitter,
};
use sdkwork_web_bootstrap::{
    infra_public_path_prefixes, shared_concurrent_admission_store, shared_idempotency_store,
    shared_rate_limit_store, ApiModuleRegistry, CompositeReadinessCheck, ReadinessCheck,
    RedisReadinessCheck,
};
use std::sync::Arc;

const APPLICATION_ID: &str = "sdkwork-aiot";

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    install_process_crypto_provider()?;
    sdkwork_web_bootstrap::init_tracing_from_env();
    let config = GatewayRuntimeConfig::from_env()?;
    sdkwork_database_sqlx::enable_process_shared_database_pool();
    let (assembly, pool) = assemble_api_router_with_database_host_and_pool()
        .await
        .map_err(std::io::Error::other)?;
    let resolver = iam_web_request_context_resolver_from_database_pool_for_audiences(
        pool.clone(),
        &[APPLICATION_ID],
    )
    .await?;
    let mut framework = build_web_framework_builder(
        resolver,
        assembly.route_manifest.clone(),
        infra_public_path_prefixes(),
    );

    let mut module_registry = ApiModuleRegistry::new();
    module_registry.add_modules(vec![assembly]);
    let mut composed = module_registry
        .try_compose("SDKWork AIoT API")
        .map_err(std::io::Error::other)?;

    if let Some(redis_url) = config.redis_url.as_deref() {
        let store_prefix = format!("{APPLICATION_ID}:web");
        framework = framework
            .rate_limit_store(shared_rate_limit_store(
                redis_url,
                format!("{store_prefix}:rate-limit"),
            )?)
            .idempotency_store(shared_idempotency_store(
                redis_url,
                format!("{store_prefix}:idempotency"),
            )?)
            .concurrent_admission_store(shared_concurrent_admission_store(
                redis_url,
                format!("{store_prefix}:concurrent-admission"),
            )?);
        let redis_readiness =
            Arc::new(RedisReadinessCheck::new(redis_url)?) as Arc<dyn ReadinessCheck>;
        composed.readiness_check =
            compose_gateway_readiness(composed.readiness_check.clone(), Some(redis_readiness));
    }

    if config.environment.is_production() {
        let postgres_pool = pool
            .as_postgres()
            .cloned()
            .ok_or("production-like AIoT gateway requires PostgreSQL")?;
        framework = framework
            .audit_emitter(Arc::new(IamAuditEmitter::new(
                postgres_pool.clone(),
                APPLICATION_ID,
                config.environment.as_str(),
            )))
            .security_event_emitter(Arc::new(IamSecurityEventEmitter::new(
                postgres_pool,
                config.environment.as_str(),
            )));
    }

    let app = composed.into_hosted(framework).router;
    sdkwork_web_bootstrap::serve(app, config.bind).await?;
    Ok(())
}

fn compose_gateway_readiness(
    application: Arc<dyn ReadinessCheck>,
    redis: Option<Arc<dyn ReadinessCheck>>,
) -> Arc<dyn ReadinessCheck> {
    match redis {
        Some(redis) => Arc::new(CompositeReadinessCheck::new(vec![application, redis])),
        None => application,
    }
}

fn install_process_crypto_provider() -> Result<(), String> {
    if rustls::crypto::CryptoProvider::get_default().is_some() {
        return Ok(());
    }
    rustls::crypto::ring::default_provider()
        .install_default()
        .map_err(|_| "failed to install the process-level Rustls crypto provider".to_owned())
}

#[cfg(test)]
mod readiness_tests {
    use std::sync::Arc;

    use sdkwork_web_bootstrap::{readyz_handler, ReadinessCheck, ReadinessFuture};

    use super::compose_gateway_readiness;

    struct FixedReadiness(Result<(), String>);

    impl ReadinessCheck for FixedReadiness {
        fn check(&self) -> ReadinessFuture<'_> {
            let result = self.0.clone();
            Box::pin(async move { result })
        }
    }

    #[tokio::test]
    async fn ready_dependencies_return_http_200() {
        let check = compose_gateway_readiness(
            Arc::new(FixedReadiness(Ok(()))),
            Some(Arc::new(FixedReadiness(Ok(())))),
        );
        let response = readyz_handler(Some(check)).await;
        assert_eq!(response.status().as_u16(), 200);
    }

    #[tokio::test]
    async fn application_readiness_error_propagates_as_http_503() {
        let check = compose_gateway_readiness(
            Arc::new(FixedReadiness(Err("database unavailable".to_owned()))),
            Some(Arc::new(FixedReadiness(Ok(())))),
        );
        let error = check.check().await.expect_err("readiness error");
        assert!(error.contains("database unavailable"));
        let response = readyz_handler(Some(check)).await;
        assert_eq!(response.status().as_u16(), 503);
    }

    #[tokio::test]
    async fn redis_readiness_error_propagates_as_http_503() {
        let check = compose_gateway_readiness(
            Arc::new(FixedReadiness(Ok(()))),
            Some(Arc::new(FixedReadiness(Err("redis timeout".to_owned())))),
        );
        let error = check.check().await.expect_err("readiness error");
        assert!(error.contains("redis timeout"));
        let response = readyz_handler(Some(check)).await;
        assert_eq!(response.status().as_u16(), 503);
    }
}
