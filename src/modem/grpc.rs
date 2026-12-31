//! Process-wide RustRadio observation listener.
use anyhow::{Context, Result};
use rustradio::iq_stream::IqServer;
use rustradio::mtgraph::MTGraph;
use tokio::runtime::{Builder, Runtime};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

pub(super) struct Listener {
    server: IqServer,
    runtime: Runtime,
    stop: Option<oneshot::Sender<()>>,
    task: JoinHandle<()>,
    #[cfg(test)]
    address: std::net::SocketAddr,
}

impl Listener {
    pub(super) fn start(address: &str) -> Result<Self> {
        let runtime = Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .context("starting RustRadio observation runtime")?;
        let listener = runtime
            .block_on(async { tokio::net::TcpListener::bind(address).await })
            .with_context(|| format!("binding grpc_listen {address}"))?;
        let address = listener.local_addr()?;
        let server = IqServer::new();
        server.register_all_streams();
        let (stop, shutdown) = oneshot::channel();
        let task = runtime.spawn({
            let server = server.clone();
            async move {
                if let Err(error) = server
                    .serve(listener, async move {
                        let _ = shutdown.await;
                    })
                    .await
                {
                    log::error!("RustRadio observation listener {address}: {error}");
                }
            }
        });
        log::info!("RustRadio observation listener on {address}");
        Ok(Self {
            server,
            runtime,
            stop: Some(stop),
            task,
            #[cfg(test)]
            address,
        })
    }

    pub(super) fn register_graph(&self, graph: &MTGraph) -> Result<()> {
        self.server
            .register_graph(graph)
            .context("publishing modem graph topology")
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        // An idle HTTP client must not hold up modem shutdown indefinitely.
        if self
            .runtime
            .block_on(async {
                tokio::time::timeout(std::time::Duration::from_secs(1), &mut self.task).await
            })
            .is_err()
        {
            self.task.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    use std::time::Duration;

    use rustradio::blocks::VectorSource;
    use rustradio::graph::GraphBuildExt;
    use rustradio::iq_stream::get_graph;

    use super::*;
    use crate::modem::tx;

    #[test]
    fn publishes_topology_and_releases_listener() -> Result<()> {
        let listener = Listener::start("127.0.0.1:0")?;
        let address = listener.address;
        let uri = format!("http://{address}");
        let fetch = || {
            listener.runtime.block_on(async {
                tokio::time::timeout(Duration::from_secs(5), get_graph(&uri))
                    .await?
                    .map_err(anyhow::Error::from)
            })
        };

        let mut graph = MTGraph::new();
        let (source, samples) = VectorSource::new(vec![0.0f32])?;
        graph.add(source);
        let samples = samples.with_name("grpc-test-samples");
        let _packets = tx::collect(&mut graph, samples, "test", &[]);
        listener.register_graph(&graph)?;
        let topology = fetch()?;
        assert_eq!(topology.blocks[1], "CollectModemBurst");
        assert!(topology.connections.iter().any(|edge| {
            edge.source == 0
                && edge.target == 1
                && edge.stream_info.as_ref().unwrap().name == "grpc-test-samples"
        }));
        assert!(
            listener
                .server
                .streams()
                .iter()
                .any(|stream| stream.name == "grpc-test-samples")
        );

        listener.register_graph(&MTGraph::new())?;
        assert!(fetch()?.blocks.is_empty());
        let error = Listener::start(&address.to_string())
            .err()
            .expect("address already bound");
        assert!(error.to_string().contains(&address.to_string()));
        drop(listener);
        TcpListener::bind(address)?;
        Ok(())
    }
}
