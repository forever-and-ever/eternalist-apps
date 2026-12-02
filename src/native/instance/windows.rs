use super::{read_record, write_record};
use crate::{ApplicationPaths, ProductIdentity, StateLock};
use anyhow::{Context as _, Result};
use std::{
    fs::{File, remove_file},
    future::{Ready, ready},
    io,
    os::windows::io::AsRawHandle as _,
    path::{Path, PathBuf},
    str,
};
use tokio::net::windows::named_pipe::{
    ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions,
};
use windows_sys::Win32::{
    System::Pipes::GetNamedPipeServerProcessId, UI::WindowsAndMessaging::AllowSetForegroundWindow,
};

const PREFIX: &str = r"\\.\pipe\eternalist-activation-";

pub(super) struct Gate {
    pipe: NamedPipeServer,
    address: String,
    _record: AddressRecord,
}

struct AddressRecord(PathBuf);

impl Gate {
    pub(super) fn bind(
        product: ProductIdentity,
        _paths: &ApplicationPaths,
        locus: &Path,
        _lock: &StateLock,
    ) -> Result<Self> {
        let mut nonce = [0_u8; 16];
        getrandom::fill(&mut nonce).map_err(io::Error::other)?;
        let address = format!(
            "{PREFIX}{}-{:032x}",
            product.slug(),
            u128::from_be_bytes(nonce)
        );
        let pipe = server(&address, true).context("bind instance activation pipe")?;
        // LockFileEx forbids other handles from reading the locked byte range,
        // so the address must be published adjacent to the Windows state lock.
        let record = AddressRecord(address_path(locus));
        write_record(&File::create(&record.0)?, address.as_bytes())
            .context("publish instance pipe address")?;
        Ok(Self {
            pipe,
            address,
            _record: record,
        })
    }

    pub(super) async fn accept(&mut self) -> io::Result<NamedPipeServer> {
        self.pipe.connect().await?;
        let next = server(&self.address, false)?;
        Ok(std::mem::replace(&mut self.pipe, next))
    }
}

impl Drop for AddressRecord {
    fn drop(&mut self) {
        let _ = remove_file(&self.0);
    }
}

fn server(address: &str, first: bool) -> io::Result<NamedPipeServer> {
    ServerOptions::new()
        .first_pipe_instance(first)
        .reject_remote_clients(true)
        .create(address)
}

pub(super) fn record(locus: &Path, _file: &File) -> io::Result<Option<Vec<u8>>> {
    match File::open(address_path(locus)) {
        Ok(file) => read_record(&file),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn address_path(locus: &Path) -> PathBuf {
    let mut name = locus.as_os_str().to_os_string();
    name.push(".address");
    PathBuf::from(name)
}

pub(super) fn dial(address: &[u8]) -> Ready<io::Result<NamedPipeClient>> {
    ready(open(address))
}

fn open(address: &[u8]) -> io::Result<NamedPipeClient> {
    let address = str::from_utf8(address).map_err(|_| io::ErrorKind::InvalidData)?;
    if !address.starts_with(PREFIX) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let pipe = ClientOptions::new().open(address)?;
    hand_foreground_to(&pipe);
    Ok(pipe)
}

#[allow(
    unsafe_code,
    reason = "Win32 supplies the local pipe server PID and foreground delegation"
)]
fn hand_foreground_to(pipe: &NamedPipeClient) {
    let mut pid = 0;
    // The owned pipe keeps the handle valid; Windows writes one u32 into pid.
    unsafe {
        if GetNamedPipeServerProcessId(pipe.as_raw_handle(), &mut pid) != 0 {
            let _ = AllowSetForegroundWindow(pid);
        }
    }
}
