use super::{read_record, write_record};
use crate::{ApplicationPaths, ProductIdentity, StateLock};
use anyhow::{Context as _, Result, ensure};
use rustix::process::geteuid;
use sha2::{Digest as _, Sha256};
use std::{
    env::temp_dir,
    ffi::OsStr,
    fs::{self, DirBuilder, File},
    io,
    os::unix::{
        ffi::OsStrExt as _,
        fs::{DirBuilderExt as _, MetadataExt as _},
    },
    path::{Path, PathBuf},
};
use tokio::net::{UnixListener, UnixStream};

const SOCKET: &str = "activate";
const SUN_PATH_LIMIT: usize = 103;

pub(super) struct Gate {
    socket: UnixListener,
    _path: SocketRoot,
}

struct SocketRoot(PathBuf);

impl Gate {
    pub(super) fn bind(
        product: ProductIdentity,
        paths: &ApplicationPaths,
        locus: &Path,
        lock: &StateLock,
    ) -> Result<Self> {
        let locus = locus.canonicalize().context("resolve instance lock file")?;
        let mut hash = Sha256::new();
        hash.update(product.identifier());
        hash.update([0]);
        hash.update(locus.as_os_str().as_bytes());
        let digest: [u8; 16] = hash.finalize()[..16].try_into().expect("128-bit prefix");
        let name = format!("ea-{:032x}", u128::from_be_bytes(digest));
        let root =
            if let Some(runtime) = paths.runtime.as_ref().filter(|runtime| {
                runtime.join(&name).join(SOCKET).as_os_str().len() <= SUN_PATH_LIMIT
            }) {
                fs::create_dir_all(runtime)
                    .with_context(|| format!("create runtime directory {}", runtime.display()))?;
                runtime.join(&name)
            } else {
                #[cfg(target_os = "linux")]
                tracing::warn!(
                    "no usable XDG runtime directory; using a private temporary activation socket"
                );
                temp_dir().join(name)
            };
        let path = root.join(SOCKET);
        ensure!(
            path.is_absolute() && path.as_os_str().len() <= SUN_PATH_LIMIT,
            "instance socket path is not an absolute Unix socket address of at most {SUN_PATH_LIMIT} bytes"
        );
        let owner = match DirBuilder::new().mode(0o700).create(&root) {
            Ok(()) => SocketRoot(root),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                let metadata = root
                    .symlink_metadata()
                    .context("inspect instance socket directory")?;
                ensure!(
                    metadata.is_dir()
                        && metadata.uid() == geteuid().as_raw()
                        && metadata.mode() & 0o777 == 0o700,
                    "instance socket directory is not private to the current user: {}",
                    root.display()
                );
                SocketRoot(root)
            }
            Err(error) => return Err(error).context("create private instance socket directory"),
        };
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("retire stale instance socket"),
        }
        let socket = UnixListener::bind(&path).context("bind instance activation socket")?;
        write_record(&lock.0, path.as_os_str().as_bytes())
            .context("publish instance socket address")?;
        Ok(Self {
            socket,
            _path: owner,
        })
    }

    pub(super) async fn accept(&mut self) -> io::Result<UnixStream> {
        self.socket.accept().await.map(|(connection, _)| connection)
    }
}

impl Drop for SocketRoot {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.0.join(SOCKET));
        let _ = fs::remove_dir(&self.0);
    }
}

pub(super) fn record(_locus: &Path, file: &File) -> io::Result<Option<Vec<u8>>> {
    read_record(file)
}

pub(super) async fn dial(address: &[u8]) -> io::Result<UnixStream> {
    let path = Path::new(OsStr::from_bytes(address));
    if !path.is_absolute() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    UnixStream::connect(path).await
}
