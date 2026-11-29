//! Asynchronous multi-connection MLLP listener (NET-10..NET-17, D-19, D-23).

use std::fs::OpenOptions;
use std::io::Write;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch, Mutex, Semaphore};
use tokio_util::codec::Framed;

const MAX_CONCURRENT_CONNECTIONS: usize = 256;
const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);
const CLIENT_IDLE_TIMEOUT: Duration = Duration::from_secs(300);

use crate::envelope::{
    format_raw_byte_preview, InboundFrame, MalformedPacketInfo, MllpCodec, DEFAULT_MAX_FRAME_BYTES,
    MAX_RAW_PREVIEW_BYTES,
};
use crate::error::NetError;
use crate::profile::{ListenerAckSetting, ListenerProfile};
use crate::tls::build_tls_acceptor;
use hl7_core::ack::{build_hl7_ack, current_hl7_timestamp, frame_ack_from_file, AckCode};
use hl7_core::record::{Record, RecordFlags, SourceTerminator};
use hl7_core::scanner::detect_record_start;

/// Events emitted by the listener to the application UI.
#[derive(Debug, Clone)]
pub enum ListenerEvent {
    /// Listener started successfully.
    Started {
        /// Listening port.
        port: u16,
    },
    /// A new client connected.
    ClientConnected {
        /// Peer socket address.
        addr: SocketAddr,
        /// Connection ID.
        conn_id: u64,
    },
    /// A client disconnected.
    ClientDisconnected {
        /// Peer socket address.
        addr: SocketAddr,
        /// Connection ID.
        conn_id: u64,
        /// Messages processed on this connection.
        messages: u64,
    },
    /// A valid HL7 message record was received over TCP/IP (NET-13).
    RecordReceived {
        /// Parsed record.
        record: Record,
        /// Raw bytes.
        raw: Vec<u8>,
        /// Remote peer address.
        peer: SocketAddr,
    },
    /// Malformed MLLP frame or unexpected/stray bytes received from a remote client.
    MalformedPacket {
        /// Connection ID.
        conn_id: u64,
        /// Structured malformed-packet diagnostic details (including `peer_addr`).
        info: MalformedPacketInfo,
    },
    /// Socket error occurred on a specific client connection (isolated per D-19).
    ClientError {
        /// Connection ID.
        conn_id: u64,
        /// Error description.
        error: String,
    },
    /// Non-fatal listener warning (e.g. missing user-defined ACK file, NET-15).
    WarningMessage(String),
    /// Fatal listener error on listening socket (stops listener, NET-14, D-19).
    FatalError(String),
    /// Listener stopped.
    Stopped,
}

/// Commands to control the running listener.
#[derive(Debug)]
pub enum ListenerCommand {
    /// Stop listening and close all connections.
    Stop,
}

/// Run the async multi-connection listener server task.
pub async fn run_listener_server(
    profile: ListenerProfile,
    event_tx: mpsc::UnboundedSender<ListenerEvent>,
    mut cmd_rx: mpsc::UnboundedReceiver<ListenerCommand>,
) -> Result<(), NetError> {
    let bind_addr = format!("{}:{}", profile.bind_address, profile.port);
    let tcp_listener = match TcpListener::bind(&bind_addr).await {
        Ok(l) => l,
        Err(e) => {
            let msg = if e.kind() == std::io::ErrorKind::AddrInUse {
                format!("Port {} is already in use.", profile.port)
            } else {
                format!("Failed to bind {}: {}", bind_addr, e)
            };
            let _ = event_tx.send(ListenerEvent::FatalError(msg.clone()));
            return Err(NetError::Io(msg));
        }
    };

    let tls_acceptor = if profile.tls.enabled {
        match build_tls_acceptor(&profile.tls) {
            Ok(acc) => Some(acc),
            Err(e) => {
                let msg = format!("TLS listener configuration error: {e}");
                let _ = event_tx.send(ListenerEvent::FatalError(msg.clone()));
                return Err(NetError::Io(msg));
            }
        }
    } else {
        None
    };

    let log_file: Option<Arc<Mutex<std::fs::File>>> =
        if let Some(ref log_path) = profile.log_to_disk_path {
            match OpenOptions::new().create(true).append(true).open(log_path) {
                Ok(f) => Some(Arc::new(Mutex::new(f))),
                Err(e) => {
                    let _ = event_tx.send(ListenerEvent::WarningMessage(format!(
                        "Failed to open disk log {}: {e}",
                        log_path.display()
                    )));
                    None
                }
            }
        } else {
            None
        };

    let _ = event_tx.send(ListenerEvent::Started { port: profile.port });

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let conn_semaphore = Arc::new(Semaphore::new(MAX_CONCURRENT_CONNECTIONS));
    let next_conn_id = Arc::new(AtomicU64::new(1));
    let profile_arc = Arc::new(profile);

    loop {
        tokio::select! {
            cmd = cmd_rx.recv() => {
                if matches!(cmd, Some(ListenerCommand::Stop) | None) {
                    let _ = shutdown_tx.send(true);
                    let _ = event_tx.send(ListenerEvent::Stopped);
                    break;
                }
            }
            accept_res = tcp_listener.accept() => {
                match accept_res {
                    Ok((stream, addr)) => {
                        let Ok(permit) = Arc::clone(&conn_semaphore).try_acquire_owned() else {
                            let _ = event_tx.send(ListenerEvent::WarningMessage(format!(
                                "Connection limit ({MAX_CONCURRENT_CONNECTIONS}) reached; rejected peer {addr}"
                            )));
                            drop(stream);
                            continue;
                        };
                        let conn_id = next_conn_id.fetch_add(1, Ordering::Relaxed);
                        let event_tx_clone = event_tx.clone();
                        let profile_clone = Arc::clone(&profile_arc);
                        let tls_acceptor_clone = tls_acceptor.clone();
                        let log_file_clone = log_file.clone();
                        let mut conn_shutdown = shutdown_rx.clone();

                        tokio::spawn(async move {
                            let _permit = permit;
                            let _ = event_tx_clone.send(ListenerEvent::ClientConnected { addr, conn_id });

                            if let Some(acceptor) = tls_acceptor_clone {
                                let accept_res = tokio::select! {
                                    _ = conn_shutdown.changed() => None,
                                    res = tokio::time::timeout(TLS_HANDSHAKE_TIMEOUT, acceptor.accept(stream)) => Some(res),
                                };
                                match accept_res {
                                    Some(Ok(Ok(tls_stream))) => {
                                        handle_connection(
                                            tls_stream,
                                            addr,
                                            conn_id,
                                            profile_clone,
                                            log_file_clone,
                                            conn_shutdown,
                                            event_tx_clone,
                                        )
                                        .await;
                                    }
                                    Some(Ok(Err(e))) => {
                                        let _ = event_tx_clone.send(ListenerEvent::ClientError {
                                            conn_id,
                                            error: format!("TLS handshake error: {e}"),
                                        });
                                    }
                                    Some(Err(_)) => {
                                        let _ = event_tx_clone.send(ListenerEvent::ClientError {
                                            conn_id,
                                            error: "TLS handshake timed out.".to_string(),
                                        });
                                    }
                                    None => {}
                                }
                            } else {
                                handle_connection(
                                    stream,
                                    addr,
                                    conn_id,
                                    profile_clone,
                                    log_file_clone,
                                    conn_shutdown,
                                    event_tx_clone,
                                )
                                .await;
                            }
                        });
                    }
                    Err(e) => {
                        let msg = format!("Fatal error accepting connection: {e}");
                        let _ = shutdown_tx.send(true);
                        let _ = event_tx.send(ListenerEvent::FatalError(msg.clone()));
                        return Err(NetError::Io(msg));
                    }
                }
            }
        }
    }

    Ok(())
}

async fn handle_connection<S>(
    stream: S,
    addr: SocketAddr,
    conn_id: u64,
    profile: Arc<ListenerProfile>,
    log_file: Option<Arc<Mutex<std::fs::File>>>,
    mut shutdown_rx: watch::Receiver<bool>,
    event_tx: mpsc::UnboundedSender<ListenerEvent>,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let codec = MllpCodec::new(profile.envelope, DEFAULT_MAX_FRAME_BYTES);
    let mut framed = Framed::new(stream, codec);
    let mut msg_counter = 0u64;

    loop {
        let frame_res = tokio::select! {
            _ = shutdown_rx.changed() => break,
            res = tokio::time::timeout(CLIENT_IDLE_TIMEOUT, framed.next()) => {
                match res {
                    Ok(Some(item)) => item,
                    Ok(None) => break,
                    Err(_) => {
                        let _ = event_tx.send(ListenerEvent::ClientError {
                            conn_id,
                            error: format!("Client {addr} idle timeout."),
                        });
                        break;
                    }
                }
            }
        };
        match frame_res {
            Ok(InboundFrame {
                payload,
                missing_start_block,
                leading_garbage,
            }) => {
                let ts = current_hl7_timestamp();
                if !leading_garbage.is_empty() {
                    let _ = event_tx.send(ListenerEvent::MalformedPacket {
                        conn_id,
                        info: MalformedPacketInfo {
                            timestamp: ts.clone(),
                            peer_addr: addr,
                            configured_host: None,
                            reason: format!(
                                "Leading non-0x{:02X} garbage bytes skipped before MLLP frame",
                                profile.envelope.start_block
                            ),
                            raw_preview: format_raw_byte_preview(
                                &leading_garbage,
                                MAX_RAW_PREVIEW_BYTES,
                            ),
                            byte_len: leading_garbage.len(),
                        },
                    });
                }
                if missing_start_block {
                    let _ = event_tx.send(ListenerEvent::MalformedPacket {
                        conn_id,
                        info: MalformedPacketInfo {
                            timestamp: ts.clone(),
                            peer_addr: addr,
                            configured_host: None,
                            reason: format!(
                                "Missing MLLP start byte 0x{:02X}",
                                profile.envelope.start_block
                            ),
                            raw_preview: format_raw_byte_preview(&payload, MAX_RAW_PREVIEW_BYTES),
                            byte_len: payload.len(),
                        },
                    });
                }

                if payload.trim_ascii().is_empty() {
                    let _ = event_tx.send(ListenerEvent::MalformedPacket {
                        conn_id,
                        info: MalformedPacketInfo {
                            timestamp: ts,
                            peer_addr: addr,
                            configured_host: None,
                            reason: "Empty MLLP payload".to_string(),
                            raw_preview: String::new(),
                            byte_len: 0,
                        },
                    });
                    continue;
                }

                // Detect delimiters and record kind
                let delims = hl7_core::delimiters::Delimiters::from_header_bytes(&payload)
                    .unwrap_or(hl7_core::delimiters::Delimiters::STANDARD);
                let Some((kind, active_delims)) = detect_record_start(&payload, delims) else {
                    let _ = event_tx.send(ListenerEvent::MalformedPacket {
                        conn_id,
                        info: MalformedPacketInfo {
                            timestamp: ts,
                            peer_addr: addr,
                            configured_host: None,
                            reason: "Unexpected non-HL7 payload inside MLLP frame".to_string(),
                            raw_preview: format_raw_byte_preview(&payload, MAX_RAW_PREVIEW_BYTES),
                            byte_len: payload.len(),
                        },
                    });
                    continue;
                };

                msg_counter += 1;

                // Optionally append to disk file atomically under a shared lock (NET-10, NET-13)
                if let Some(ref shared_file) = log_file {
                    let mut buf = Vec::with_capacity(payload.len() + 2);
                    buf.extend_from_slice(&payload);
                    if !payload.ends_with(b"\r") && !payload.ends_with(b"\n") {
                        buf.extend_from_slice(b"\r\n");
                    }
                    let mut guard = shared_file.lock().await;
                    if let Err(e) = guard.write_all(&buf).and_then(|()| guard.flush()) {
                        let _ = event_tx.send(ListenerEvent::WarningMessage(format!(
                            "Failed writing received message to disk log: {e}"
                        )));
                    }
                }

                let record = Record::from_normalized_bytes(
                    payload.clone(),
                    kind,
                    active_delims,
                    SourceTerminator::Unknown,
                    RecordFlags {
                        missing_start_block,
                        unknown_charset: false,
                    },
                );

                let _ = event_tx.send(ListenerEvent::RecordReceived {
                    record,
                    raw: payload.clone(),
                    peer: addr,
                });

                // Send ACK if configured (NET-15), respecting opt-in MSH-15/16=NE suppression
                if profile.send_ack {
                    if profile.respect_ack_modes && hl7_core::msh_suppresses_ack(&payload) {
                        let _ = event_tx.send(ListenerEvent::WarningMessage(format!(
                            "ACK suppressed per MSH-15/16=NE (peer {addr})"
                        )));
                        continue;
                    }
                    let (ack_payload, already_framed) = match &profile.ack_setting {
                        ListenerAckSetting::SimpleHex(hex_str) => (
                            parse_hex_bytes(hex_str)
                                .unwrap_or_else(|| vec![0x0B, 0x06, 0x1C, 0x0D]),
                            true,
                        ),
                        ListenerAckSetting::GeneratedHl7 { code } => {
                            let ack_code =
                                AckCode::from_bytes(code.as_bytes()).unwrap_or(AckCode::AA);
                            (build_hl7_ack(&payload, ack_code, None), false)
                        }
                        ListenerAckSetting::FromFile(path) => {
                            let content = tokio::fs::read(path).await.ok();
                            if content.is_none() {
                                let _ = event_tx.send(ListenerEvent::WarningMessage(
                                    "Custom ACK file not found; sending null ACK frame."
                                        .to_string(),
                                ));
                            }
                            let env = hl7_core::MllpEnvelope {
                                start_block: profile.envelope.start_block,
                                end_data: profile.envelope.end_data,
                                end_block: profile.envelope.end_block,
                            };
                            (frame_ack_from_file(content.as_deref(), env), true)
                        }
                    };

                    let send_res: Result<(), String> = if already_framed {
                        match framed.get_mut().write_all(&ack_payload).await {
                            Ok(()) => framed.get_mut().flush().await.map_err(|e| e.to_string()),
                            Err(e) => Err(e.to_string()),
                        }
                    } else {
                        framed
                            .send(&ack_payload[..])
                            .await
                            .map_err(|e| e.to_string())
                    };
                    if let Err(e) = send_res {
                        let _ = event_tx.send(ListenerEvent::ClientError {
                            conn_id,
                            error: format!("Failed sending ACK: {e}"),
                        });
                        break;
                    }
                }
            }
            Err(e) => {
                let ts = current_hl7_timestamp();
                match &e {
                    NetError::MalformedFrame {
                        reason,
                        raw_preview,
                        total_bytes,
                    } => {
                        let _ = event_tx.send(ListenerEvent::MalformedPacket {
                            conn_id,
                            info: MalformedPacketInfo {
                                timestamp: ts,
                                peer_addr: addr,
                                configured_host: None,
                                reason: reason.clone(),
                                raw_preview: raw_preview.clone(),
                                byte_len: *total_bytes,
                            },
                        });
                    }
                    NetError::FrameTooLarge {
                        max_bytes,
                        actual_bytes,
                        raw_preview,
                    } => {
                        let _ = event_tx.send(ListenerEvent::MalformedPacket {
                            conn_id,
                            info: MalformedPacketInfo {
                                timestamp: ts,
                                peer_addr: addr,
                                configured_host: None,
                                reason: format!(
                                    "Oversized MLLP frame exceeded {max_bytes} bytes ({actual_bytes} bytes)"
                                ),
                                raw_preview: raw_preview.clone(),
                                byte_len: *actual_bytes,
                            },
                        });
                    }
                    NetError::Io(_) => {}
                }
                let _ = event_tx.send(ListenerEvent::ClientError {
                    conn_id,
                    error: format!("Frame error from {addr}: {e}"),
                });
                break;
            }
        }
    }

    let _ = event_tx.send(ListenerEvent::ClientDisconnected {
        addr,
        conn_id,
        messages: msg_counter,
    });
}

fn parse_hex_bytes(input: &str) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    for token in input.split_whitespace() {
        let clean = token
            .strip_prefix("0x")
            .or_else(|| token.strip_prefix("0X"))
            .unwrap_or(token);
        let b = u8::from_str_radix(clean, 16).ok()?;
        bytes.push(b);
    }
    if bytes.is_empty() {
        None
    } else {
        Some(bytes)
    }
}
