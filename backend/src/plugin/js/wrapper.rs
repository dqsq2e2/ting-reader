use crate::core::app::error::PluginErrorKind;
use serde_json::Value;
use std::thread;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tracing::{error, info};

use super::super::types::{Plugin, PluginContext, PluginInvocationContext, PluginMetadata};
use super::plugin::JavaScriptPluginLoader;
use crate::core::app::error::{Result, TingError};
use crate::plugin::PluginHostGatewayHandle;

/// Command sent to the JS worker thread
enum JsCommand {
    Initialize {
        context: PluginContext,
        resp: oneshot::Sender<Result<()>>,
    },
    Shutdown {
        resp: oneshot::Sender<Result<()>>,
    },
    CallFunction {
        name: String,
        args: Value,
        context: PluginInvocationContext,
        resp: oneshot::Sender<Result<Value>>,
    },
    GarbageCollect {
        resp: oneshot::Sender<Result<()>>,
    },
}

/// Wrapper for JavaScript plugins to make them Send + Sync
///
/// This struct spawns a dedicated thread for the JS runtime and communicates
/// with it via channels. This bridges the gap between the multi-threaded
/// PluginManager and the single-threaded Deno runtime.
pub struct JavaScriptPluginWrapper {
    metadata: PluginMetadata,
    tx: mpsc::Sender<JsCommand>,
    worker: tokio::sync::Mutex<Option<thread::JoinHandle<()>>>,
}

impl JavaScriptPluginWrapper {
    /// Create a new JavaScript plugin wrapper
    pub fn new(loader: JavaScriptPluginLoader) -> Result<Self> {
        Self::new_with_host_gateway(loader, None)
    }

    pub fn new_with_host_gateway(
        loader: JavaScriptPluginLoader,
        host_gateway: Option<PluginHostGatewayHandle>,
    ) -> Result<Self> {
        Self::new_with_limits(loader, host_gateway, Default::default())
    }

    pub(crate) fn new_with_limits(
        loader: JavaScriptPluginLoader,
        host_gateway: Option<PluginHostGatewayHandle>,
        limits: crate::plugin::sandbox::ResourceLimits,
    ) -> Result<Self> {
        let metadata = loader.metadata().clone();
        let plugin_id = format!("{}@{}", metadata.name, metadata.version);
        let plugin_dir = loader.plugin_dir().to_path_buf();

        // Create channel for communication
        let (tx, mut rx) = mpsc::channel::<JsCommand>(32);

        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<()>>(1);

        let plugin_id_clone = plugin_id.clone();
        let plugin_id_clone2 = plugin_id.clone(); // For panic handler
        let _metadata_clone = metadata.clone();
        let host_gateway_for_thread = host_gateway.clone();

        // Spawn dedicated thread for this plugin
        let thread_result = thread::Builder::new()
            .name(format!("js-plugin-{}", plugin_id))
            .spawn(move || {
                info!("Starting JS worker thread for {}", plugin_id_clone);

                // Wrap entire thread logic to catch panics
                let thread_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    // Create single-threaded Tokio runtime
                    let rt = match tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                    {
                        Ok(rt) => rt,
                        Err(e) => {
                            let err_msg = format!("Failed to create Tokio runtime: {}", e);
                            error!("{} for {}", err_msg, plugin_id_clone);
                            let _ = ready_tx.send(Err(TingError::plugin_load(
                                PluginErrorKind::Loading,
                                "javascript.create_worker",
                                err_msg,
                            )
                            .with_source(anyhow::Error::new(e))));
                            return;
                        }
                    };

                    // Run the local task set
                    let local = tokio::task::LocalSet::new();

                    local.block_on(&rt, async move {
                        // Create loader
                        let loader = match JavaScriptPluginLoader::new(plugin_dir) {
                            Ok(l) => l,
                            Err(e) => {
                                let err_msg = format!("Failed to initialize JS loader: {}", e);
                                error!("{} for {}", err_msg, plugin_id_clone);
                                let _ = ready_tx.send(Err(TingError::plugin_load(
                                    PluginErrorKind::Loading,
                                    "javascript.create_loader",
                                    err_msg,
                                )
                                .with_source(e)));
                                return;
                            }
                        };

                        // Create executor
                        let mut executor = match loader
                            .create_executor_with_limits(host_gateway_for_thread.clone(), limits)
                        {
                            Ok(e) => e,
                            Err(e) => {
                                let err_msg = format!("Failed to create JS executor: {}", e);
                                error!("{} for {}", err_msg, plugin_id_clone);
                                let _ = ready_tx.send(Err(TingError::plugin_load(
                                    PluginErrorKind::Loading,
                                    "javascript.create_executor",
                                    err_msg,
                                )
                                .with_source(e)));
                                return;
                            }
                        };

                        // Load the module with timeout
                        match tokio::time::timeout(Duration::from_secs(30), executor.load_module())
                            .await
                        {
                            Ok(Ok(())) => {
                                info!("JS executor ready for {}", plugin_id_clone);
                                if ready_tx.send(Ok(())).is_err() {
                                    return;
                                }
                            }
                            Ok(Err(e)) => {
                                let err_msg = format!("Failed to load JS module: {}", e);
                                error!("{} for {}", err_msg, plugin_id_clone);
                                let _ = ready_tx.send(Err(TingError::plugin_load(
                                    PluginErrorKind::Loading,
                                    "javascript.load_module",
                                    err_msg,
                                )
                                .with_source(e)));
                                return;
                            }
                            Err(error) => {
                                let err_msg = "Module load timeout after 30s".to_string();
                                error!("{} for {}", err_msg, plugin_id_clone);
                                let _ = ready_tx.send(Err(TingError::timeout(
                                    crate::core::app::error::DeadlineErrorKind::Elapsed,
                                    "javascript.load_module",
                                    err_msg,
                                )
                                .with_source(anyhow::Error::new(error))));
                                return;
                            }
                        }

                        // Message loop
                        while let Some(cmd) = rx.recv().await {
                            match cmd {
                                JsCommand::Initialize { context, resp } => {
                                    let config = context.config.clone();
                                    let data_dir = context.data_dir.clone();

                                    let result = executor
                                        .initialize(config, data_dir)
                                        .await
                                        .map_err(js_execution_error);

                                    if executor.is_unavailable() {
                                        rx.close();
                                        let _ = resp.send(result);
                                        break;
                                    }
                                    let _ = resp.send(result);
                                }
                                JsCommand::Shutdown { resp } => {
                                    let result =
                                        executor.shutdown().await.map_err(js_execution_error);

                                    let _ = resp.send(result);
                                    break;
                                }
                                JsCommand::CallFunction {
                                    name,
                                    args,
                                    context,
                                    resp,
                                } => {
                                    if resp.is_closed() {
                                        continue;
                                    }
                                    let result = executor
                                        .call_function_with_context::<Value, Value>(
                                            &name, args, &context,
                                        )
                                        .await
                                        .map_err(js_execution_error);

                                    if executor.is_unavailable() {
                                        rx.close();
                                        let _ = resp.send(result);
                                        break;
                                    }
                                    let _ = resp.send(result);
                                }
                                JsCommand::GarbageCollect { resp } => {
                                    let result = executor.garbage_collect().map_err(|e| {
                                        let message = e.to_string();
                                        TingError::plugin_execution(
                                            PluginErrorKind::Runtime,
                                            "new_with_limits::plugin_execution",
                                            message,
                                        )
                                        .with_source(anyhow::anyhow!(e))
                                    });

                                    let _ = resp.send(result);
                                }
                            }
                        }

                        info!("JS worker thread for {} exiting normally", plugin_id_clone);
                    });
                }));

                // Handle panic
                if let Err(panic_err) = thread_result {
                    let panic_msg = if let Some(s) = panic_err.downcast_ref::<&str>() {
                        s.to_string()
                    } else if let Some(s) = panic_err.downcast_ref::<String>() {
                        s.clone()
                    } else {
                        "Unknown panic".to_string()
                    };
                    error!(
                        "JS worker thread panicked for {}: {}",
                        plugin_id_clone2, panic_msg
                    );
                }
            });

        // Check if thread spawn failed
        let worker = thread_result.map_err(|e| {
            let message = format!("Failed to spawn thread: {}", e);
            TingError::plugin_load(
                PluginErrorKind::Communication,
                "new_with_limits::plugin_load",
                message,
            )
            .with_source(anyhow::anyhow!(e))
        })?;

        ready_rx
            .recv_timeout(Duration::from_secs(35))
            .map_err(|error| {
                TingError::plugin_load(
                    PluginErrorKind::Communication,
                    "javascript.create_worker",
                    format!("JS worker did not signal readiness: {error}"),
                )
            })??;
        Ok(Self {
            metadata,
            tx,
            worker: tokio::sync::Mutex::new(Some(worker)),
        })
    }
}

fn js_execution_error(error: anyhow::Error) -> TingError {
    match error.downcast::<TingError>() {
        Ok(error) => error,
        Err(error) => TingError::plugin_execution(
            PluginErrorKind::Runtime,
            "js_execution_error::plugin_execution",
            error.to_string(),
        )
        .with_source(error),
    }
}

#[async_trait::async_trait]
impl Plugin for JavaScriptPluginWrapper {
    async fn invoke(
        &self,
        operation: &str,
        input: Value,
        context: &PluginInvocationContext,
    ) -> crate::core::app::error::Result<Value> {
        self.call_function(operation, input, context).await
    }

    fn metadata(&self) -> &PluginMetadata {
        &self.metadata
    }

    fn is_available(&self) -> bool {
        !self.tx.is_closed()
    }

    async fn initialize(&self, context: &PluginContext) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();

        self.tx
            .send(JsCommand::Initialize {
                context: context.clone(),
                resp: resp_tx,
            })
            .await
            .map_err(|e| {
                TingError::plugin_execution(
                    PluginErrorKind::Communication,
                    "initialize::plugin_execution",
                    format!("Failed to send init command: {}", e),
                )
            })?;

        // Await response
        match resp_rx.await {
            Ok(res) => res,
            Err(_) => Err(TingError::plugin_execution(
                PluginErrorKind::Communication,
                "initialize::plugin_execution",
                "Channel closed".to_string(),
            )),
        }
    }

    async fn shutdown(&self) -> Result<()> {
        let mut handle = self.worker.lock().await;
        let Some(worker) = handle.take() else {
            return Ok(());
        };
        let (resp, reply) = oneshot::channel();
        let already_closed = self.tx.send(JsCommand::Shutdown { resp }).await.is_err();
        // The shutdown reply precedes the destruction of the isolate and its allocator.
        let result = reply.await;
        let joined = tokio::task::spawn_blocking(move || worker.join().is_ok()).await;
        if already_closed && matches!(joined, Ok(true)) {
            return Ok(());
        }
        if let (Ok(true), Ok(result)) = (joined, result) {
            return result;
        }
        Err(TingError::plugin_execution(
            PluginErrorKind::Communication,
            "javascript.shutdown",
            "JS worker exited without completing shutdown".into(),
        ))
    }

    async fn garbage_collect(&self) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();

        self.tx
            .send(JsCommand::GarbageCollect { resp: resp_tx })
            .await
            .map_err(|e| {
                TingError::plugin_execution(
                    PluginErrorKind::Communication,
                    "garbage_collect::plugin_execution",
                    format!("Failed to send gc command: {}", e),
                )
            })?;

        match resp_rx.await {
            Ok(res) => res,
            Err(_) => Err(TingError::plugin_execution(
                PluginErrorKind::Communication,
                "garbage_collect::plugin_execution",
                "Channel closed".to_string(),
            )),
        }
    }
}

// Add method to call arbitrary functions (not part of Plugin trait but used by Manager)
impl JavaScriptPluginWrapper {
    pub async fn call_function(
        &self,
        name: &str,
        args: Value,
        context: &PluginInvocationContext,
    ) -> Result<Value> {
        let (resp_tx, resp_rx) = oneshot::channel();

        self.tx
            .send(JsCommand::CallFunction {
                name: name.to_string(),
                args,
                context: context.clone(),
                resp: resp_tx,
            })
            .await
            .map_err(|e| {
                TingError::plugin_execution(
                    PluginErrorKind::Communication,
                    "call_function::plugin_execution",
                    format!("Failed to send call command: {}", e),
                )
            })?;

        match resp_rx.await {
            Ok(res) => res,
            Err(_) => Err(TingError::plugin_execution(
                PluginErrorKind::Communication,
                "call_function::plugin_execution",
                "Channel closed".to_string(),
            )),
        }
    }
}
