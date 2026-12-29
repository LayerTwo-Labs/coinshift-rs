//! Request and response logger for the RPC server and its clients

use futures::future::Either;
use jsonrpsee::{
    core::{
        middleware::{
            Batch, BatchEntry, Notification, RpcServiceT,
            layer::{RpcLogger, RpcLoggerLayer},
        },
        traits::ToJson,
    },
    types::Request,
};

/// Methods with a wallet secret in the parameters or in the response
const SECRET_METHODS: &[&str] =
    &["generate_mnemonic", "set_seed_from_mnemonic"];

/// `false` for the events in which jsonrpsee logs a full HTTP body. A log
/// subscriber must drop them, because a body can hold a wallet secret.
pub fn is_loggable(metadata: &tracing::Metadata<'_>) -> bool {
    metadata.target() != "jsonrpsee-http"
}

/// Logs each call at `TRACE`, but not a call that carries a wallet secret
#[derive(Clone, Copy, Debug)]
pub struct RedactingLoggerLayer {
    logger: RpcLoggerLayer,
}

impl RedactingLoggerLayer {
    /// `max` is the maximum length of a logged request or response
    pub fn new(max: u32) -> Self {
        Self {
            logger: RpcLoggerLayer::new(max),
        }
    }
}

impl<S> tower::Layer<S> for RedactingLoggerLayer
where
    S: Clone,
{
    type Service = RedactingLogger<S>;

    fn layer(&self, service: S) -> Self::Service {
        RedactingLogger {
            logged: self.logger.layer(service.clone()),
            service,
        }
    }
}

#[derive(Clone, Debug)]
pub struct RedactingLogger<S> {
    logged: RpcLogger<S>,
    service: S,
}

impl<S> RpcServiceT for RedactingLogger<S>
where
    S: RpcServiceT + Send + Sync + Clone + 'static,
    S::MethodResponse: ToJson,
    S::BatchResponse: ToJson,
{
    type MethodResponse = S::MethodResponse;
    type NotificationResponse = S::NotificationResponse;
    type BatchResponse = S::BatchResponse;

    fn call<'a>(
        &self,
        request: Request<'a>,
    ) -> impl Future<Output = Self::MethodResponse> + Send + 'a {
        if SECRET_METHODS.contains(&request.method_name()) {
            Either::Left(self.service.call(request))
        } else {
            Either::Right(self.logged.call(request))
        }
    }

    fn batch<'a>(
        &self,
        batch: Batch<'a>,
    ) -> impl Future<Output = Self::BatchResponse> + Send + 'a {
        let has_secret = batch.iter().flatten().any(|entry| {
            let method = match entry {
                BatchEntry::Call(request) => request.method_name(),
                BatchEntry::Notification(notification) => {
                    notification.method_name()
                }
            };
            SECRET_METHODS.contains(&method)
        });
        if has_secret {
            Either::Left(self.service.batch(batch))
        } else {
            Either::Right(self.logged.batch(batch))
        }
    }

    fn notification<'a>(
        &self,
        notification: Notification<'a>,
    ) -> impl Future<Output = Self::NotificationResponse> + Send + 'a {
        if SECRET_METHODS.contains(&notification.method_name()) {
            Either::Left(self.service.notification(notification))
        } else {
            Either::Right(self.logged.notification(notification))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io,
        sync::{Arc, Mutex},
    };

    use jsonrpsee::{
        RpcModule,
        core::{
            client::ClientT as _, middleware::RpcServiceBuilder,
            params::BatchRequestBuilder,
        },
        http_client::HttpClientBuilder,
        rpc_params,
        server::Server,
    };

    use tracing_subscriber::{
        filter::filter_fn, layer::SubscriberExt as _,
        util::SubscriberInitExt as _,
    };

    use super::{RedactingLoggerLayer, is_loggable};

    #[derive(Clone, Default)]
    struct LogBuffer(Arc<Mutex<Vec<u8>>>);

    impl io::Write for LogBuffer {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn trace_log_holds_no_wallet_secret() -> anyhow::Result<()> {
        let log = LogBuffer::default();
        let log_layer = tracing_subscriber::fmt::layer().with_writer({
            let log = log.clone();
            move || log.clone()
        });
        tracing_subscriber::registry()
            .with(filter_fn(is_loggable))
            .with(log_layer)
            .init();

        let middleware =
            || RpcServiceBuilder::new().layer(RedactingLoggerLayer::new(1024));
        let server = Server::builder()
            .set_rpc_middleware(middleware())
            .build("127.0.0.1:0")
            .await?;
        let url = format!("http://{}", server.local_addr()?);
        let mut module = RpcModule::new(());
        module.register_method("getblockcount", |_, _, _| "public result")?;
        module.register_method("generate_mnemonic", |_, _, _| "secret new")?;
        module.register_method("set_seed_from_mnemonic", |_, _, _| ())?;
        let handle = server.start(module);
        let client = HttpClientBuilder::default()
            .set_rpc_middleware(middleware())
            .build(url)?;

        let blockcount: String = client
            .request("getblockcount", rpc_params!["public param"])
            .await?;
        assert_eq!(blockcount, "public result");
        let mnemonic: String =
            client.request("generate_mnemonic", rpc_params![]).await?;
        assert_eq!(mnemonic, "secret new");
        let () = client
            .request("set_seed_from_mnemonic", rpc_params!["secret old"])
            .await?;
        let mut batch = BatchRequestBuilder::new();
        batch.insert("getblockcount", rpc_params![])?;
        batch.insert("set_seed_from_mnemonic", rpc_params!["secret old"])?;
        let responses =
            client.batch_request::<serde_json::Value>(batch).await?;
        assert_eq!(responses.num_successful_calls(), 2);
        handle.stop()?;

        let log = String::from_utf8(log.0.lock().unwrap().clone())?;
        assert!(log.contains("public param"));
        assert!(log.contains("public result"));
        assert!(!log.contains("secret"), "{log}");
        Ok(())
    }
}
