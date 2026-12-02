use super::{NativeWake, Spark};
use crate::{ApplicationPaths, Ingress, ProductIdentity, StateLock};
use anyhow::{Context as _, Result};
use std::{
    fs::File,
    io::{self, Read as _, Seek as _, Write as _},
    path::{Path, PathBuf},
    thread::{Builder as Thread, JoinHandle},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _},
    runtime::{Builder, Runtime},
    sync::oneshot::{self, Sender},
    time::{sleep, timeout},
};

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
use unix::{Gate, dial, record};
#[cfg(windows)]
use windows::{Gate, dial, record};

const REPLY_BUDGET: Duration = Duration::from_secs(2);
const ADDRESS_RETRY: Duration = Duration::from_millis(20);
const ADDRESS_LIMIT: u64 = 256;
const TOKEN_LIMIT: usize = 4096;
const ACTIVATE: u8 = 1;
const ACK: u8 = 2;

pub(super) enum Admission {
    Primary(Primary),
    Forwarded,
}

pub(super) struct Primary {
    gate: Gate,
    runtime: Runtime,
    lock: StateLock,
}

pub(super) struct Listener {
    stop: Option<Sender<()>>,
    worker: Option<JoinHandle<()>>,
    _lock: StateLock,
}

#[derive(Debug)]
pub(super) struct Request {
    pub(super) activation: LaunchActivation,
    pub(super) acknowledged: Sender<()>,
}

#[derive(Debug)]
pub(super) struct LaunchActivation {
    pub(super) wayland: String,
    pub(super) x11: String,
}

pub(super) fn admit(
    product: ProductIdentity,
    ingress: &Ingress,
    locus: impl FnOnce(&ApplicationPaths) -> PathBuf,
) -> Result<Admission> {
    let paths = ApplicationPaths::claim_from(product, ingress)?;
    let locus = locus(&paths);
    let claim = StateLock::try_claim(&locus)?;
    let runtime = Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()
        .context("initialize instance activation I/O")?;
    match claim {
        Ok(lock) => {
            let gate = {
                let _runtime = runtime.enter();
                Gate::bind(product, &paths, &locus, &lock)?
            };
            Ok(Admission::Primary(Primary {
                gate,
                runtime,
                lock,
            }))
        }
        Err(file) => {
            let activation = LaunchActivation {
                wayland: environment_token("XDG_ACTIVATION_TOKEN"),
                x11: environment_token("DESKTOP_STARTUP_ID"),
            };
            runtime
                .block_on(timeout_in_runtime(&locus, &file, activation))
                .with_context(|| {
                    format!("{} is already running but not responding", product.name())
                })?;
            Ok(Admission::Forwarded)
        }
    }
}

async fn timeout_in_runtime(locus: &Path, file: &File, activation: LaunchActivation) -> Result<()> {
    timeout(REPLY_BUDGET, forward(locus, file, activation)).await??;
    Ok(())
}

async fn forward(locus: &Path, file: &File, activation: LaunchActivation) -> io::Result<()> {
    let mut peer = loop {
        if let Some(address) = record(locus, file)?
            && let Ok(peer) = dial(&address).await
        {
            break peer;
        }
        sleep(ADDRESS_RETRY).await;
    };
    peer.write_u8(ACTIVATE).await?;
    for token in [activation.wayland, activation.x11] {
        peer.write_u16(u16::try_from(token.len()).expect("bounded activation token length"))
            .await?;
        peer.write_all(token.as_bytes()).await?;
    }
    if peer.read_u8().await? != ACK {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(())
}

impl Primary {
    pub(super) fn listen(self, wake: NativeWake) -> Result<Listener> {
        let Self {
            mut gate,
            runtime,
            lock,
        } = self;
        let (stop, stopped) = oneshot::channel();
        let worker = Thread::new()
            .name("instance-activation".to_owned())
            .spawn(move || {
                runtime.block_on(async {
                    tokio::select! {
                        biased;
                        _ = stopped => {}
                        result = serve(&mut gate, &wake) => {
                            if let Err(error) = result {
                                tracing::error!(%error, "instance activation listener stopped");
                            }
                        }
                    }
                });
            })
            .context("start the instance activation listener")?;
        Ok(Listener {
            stop: Some(stop),
            worker: Some(worker),
            _lock: lock,
        })
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        drop(self.stop.take()); // Closing the channel cancels even an idle accept.
        if let Some(worker) = self.worker.take()
            && worker.join().is_err()
        {
            tracing::error!("instance activation listener panicked");
        }
    }
}

async fn serve(gate: &mut Gate, wake: &NativeWake) -> io::Result<()> {
    loop {
        let mut peer = gate.accept().await?;
        let Ok(Ok(activation)) = timeout(REPLY_BUDGET, receive(&mut peer)).await else {
            continue;
        };
        let (acknowledged, receipt) = oneshot::channel();
        if !wake.send(Spark::Activate(Request {
            activation,
            acknowledged,
        })) {
            return Ok(());
        }
        // At most one activation can be outstanding even if the UI thread stalls.
        if receipt.await.is_err() {
            return Ok(());
        }
        let _ = timeout(REPLY_BUDGET, acknowledge(&mut peer)).await;
    }
}

async fn receive(peer: &mut (impl AsyncRead + Unpin)) -> io::Result<LaunchActivation> {
    if peer.read_u8().await? != ACTIVATE {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(LaunchActivation {
        wayland: read_token(peer).await?,
        x11: read_token(peer).await?,
    })
}

async fn acknowledge(peer: &mut (impl AsyncRead + AsyncWrite + Unpin)) -> io::Result<()> {
    peer.write_u8(ACK).await?;
    // A Windows pipe drops unread bytes when the server disconnects. Hold it
    // until the client reads the acknowledgement and closes its end.
    #[cfg(windows)]
    let _ = peer.read_u8().await;
    Ok(())
}

async fn read_token(peer: &mut (impl AsyncRead + Unpin)) -> io::Result<String> {
    let length = usize::from(peer.read_u16().await?);
    if length > TOKEN_LIMIT {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut bytes = vec![0; length];
    peer.read_exact(&mut bytes).await?;
    if bytes.contains(&0) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    String::from_utf8(bytes).map_err(|_| io::ErrorKind::InvalidData.into())
}

fn environment_token(key: &str) -> String {
    std::env::var(key)
        .ok()
        .filter(|token| token.len() <= TOKEN_LIMIT && !token.contains('\0'))
        .unwrap_or_default()
}

fn read_record(mut file: &File) -> io::Result<Option<Vec<u8>>> {
    file.rewind()?;
    let mut address = Vec::new();
    file.take(ADDRESS_LIMIT).read_to_end(&mut address)?;
    if address.pop() == Some(0) && !address.is_empty() && !address.contains(&0) {
        Ok(Some(address))
    } else {
        Ok(None)
    }
}

fn write_record(mut file: &File, address: &[u8]) -> io::Result<()> {
    if address.len() as u64 >= ADDRESS_LIMIT {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    file.rewind()?;
    file.set_len(0)?;
    file.write_all(address)?;
    file.write_all(&[0])
}
