//! The client half of `moby.buildkit.v1.Control/Session`: the `POST /session` hijack, carried into the
//! workspace's own `buildkitd` (`specs/buildkit-support.md` §4.1).
//!
//! A `docker build` that takes the daemon's BuildKit path opens **two** h2c connections. `POST /grpc`
//! is the full BuildKit gRPC API, and it is proxied to the daemon socket byte for byte — the client's
//! own gRPC client talks straight to `buildkitd`. `POST /session` is the client's **session server**
//! (filesync for the build context, registry auth, secrets), and there the direction is reversed: the
//! daemon dials *into* the client. A separate `buildkitd` process cannot reach a connection this server
//! hijacked, so this module hands that connection over through the one RPC that exists for exactly
//! that purpose — `Control.Session`, a bidirectional stream of `BytesMessage`s which `buildkitd` wraps
//! as a `net.Conn` and dials as a gRPC client (`session/grpchijack`, `control/control.go`).
//!
//! The pump is therefore symmetric and protocol-blind: bytes the client's session server writes are
//! sent as `BytesMessage`s, and every `BytesMessage` the daemon sends is written back. Neither HTTP/2
//! nor the session's own gRPC is parsed here: that conversation belongs to the client and the daemon.

use std::path::{Path, PathBuf};

use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};

/// `moby.buildkit.v1.BytesMessage` — the **only** message this side has to know. Written by hand with
/// `prost` so no `protoc` and no generated code is needed for one `bytes data = 1;`.
#[derive(Clone, PartialEq, prost::Message)]
pub struct BytesMessage {
    #[prost(bytes = "vec", tag = "1")]
    pub data: Vec<u8>,
}

/// The `X-Docker-Expose-Session-*` headers of one `/session` request, forwarded as gRPC metadata so
/// `buildkitd` registers the session under the client's own id and learns which methods it exposes.
pub type SessionMetadata = Vec<(String, String)>;

/// Carry one hijacked `/session` connection into the workspace daemon's `Control.Session` stream, and
/// pump until either side ends.
pub async fn bridge<S>(socket: PathBuf, metadata: SessionMetadata, client: S) -> Result<(), String>
where
    S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
{
    let channel = connect(&socket).await?;
    let (outbound, outbound_rx) = tokio::sync::mpsc::channel::<BytesMessage>(16);
    let mut request = tonic::Request::new(tokio_stream::wrappers::ReceiverStream::new(outbound_rx));
    let mut names = Vec::new();
    for (name, value) in metadata {
        names.push(name.clone());
        let Ok(key) = name.parse::<tonic::metadata::MetadataKey<tonic::metadata::Ascii>>() else {
            continue;
        };
        let Ok(value) = value.parse::<tonic::metadata::MetadataValue<tonic::metadata::Ascii>>() else {
            continue;
        };
        request.metadata_mut().append(key, value);
    }
    harness_log::debug(
        "harness-docker-admin",
        format!("BuildKit session: metadata {names:?} to {}", socket.display()),
    );

    let mut grpc = tonic::client::Grpc::new(channel);
    grpc.ready()
        .await
        .map_err(|err| format!("the BuildKit session is not ready: {err}"))?;
    let response: tonic::Response<tonic::Streaming<BytesMessage>> = grpc
        .streaming(
            request,
            hyper::http::uri::PathAndQuery::from_static("/moby.buildkit.v1.Control/Session"),
            tonic::codec::ProstCodec::default(),
        )
        .await
        .map_err(|status| format!("cannot open the BuildKit session: {status}"))?;
    let mut inbound = response.into_inner();
    harness_log::debug("harness-docker-admin", "BuildKit session: Control.Session opened");

    let (mut client_read, mut client_write) = tokio::io::split(client);
    let to_daemon = tokio::spawn(async move {
        let mut buffer = vec![0u8; 32 * 1024];
        loop {
            match client_read.read(&mut buffer).await {
                // The client's session server ended, or the connection went: dropping the sender ends
                // the request stream, which is how the daemon learns the session is over.
                Ok(0) | Err(_) => break,
                Ok(read) => {
                    if outbound
                        .send(BytesMessage { data: buffer[..read].to_vec() })
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            }
        }
    });

    let mut to_client = 0usize;
    loop {
        match inbound.message().await {
            Ok(Some(message)) => {
                if message.data.is_empty() {
                    continue;
                }
                to_client += message.data.len();
                if client_write.write_all(&message.data).await.is_err() || client_write.flush().await.is_err() {
                    break;
                }
            }
            Ok(None) | Err(_) => break,
        }
    }
    harness_log::debug("harness-docker-admin", format!("BuildKit session: ended, {to_client} bytes to the client"));
    to_daemon.abort();
    Ok(())
}

/// A gRPC channel to the daemon's unix socket: h2c over `AF_UNIX`, which is what the launcher's
/// `buildkitd` speaks. Shared with the `/grpc` proxy, whose `Content` reads open their own channel.
pub(super) async fn connect(socket: &Path) -> Result<tonic::transport::Channel, String> {
    let path = socket.to_path_buf();
    tonic::transport::Endpoint::try_from("http://localhost")
        .map_err(|err| format!("cannot address the BuildKit daemon: {err}"))?
        .connect_with_connector(tower::service_fn(move |_| {
            let path = path.clone();
            async move {
                let stream = tokio::net::UnixStream::connect(path).await?;
                Ok::<_, std::io::Error>(hyper_util::rt::TokioIo::new(stream))
            }
        }))
        .await
        .map_err(|err| format!("cannot reach the BuildKit daemon at {}: {err}", socket.display()))
}
