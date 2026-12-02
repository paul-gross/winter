//! The provider host of the component tests that hand a stand-in provider to a library entry.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io;
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use time::OffsetDateTime;
use winter_workspace_core::{
    FileId, HttpError, LockGuard, ProcStat, ProviderHost, Proxies, Signal, SignalError,
};

/// A host whose clock stands still and whose HTTP replies and calls are scripted.
#[derive(Default)]
pub struct ScriptedHost {
    pub http_results: BTreeMap<String, Result<u16, HttpError>>,
    pub http_calls: Mutex<Vec<(String, Duration, Proxies)>>,
}

impl ProviderHost for ScriptedHost {
    fn http_get(&self, url: &str, timeout: Duration, proxies: &Proxies) -> Result<u16, HttpError> {
        self.http_calls.lock().expect("HTTP calls").push((
            url.to_owned(),
            timeout,
            proxies.clone(),
        ));
        self.http_results
            .get(url)
            .cloned()
            .unwrap_or_else(|| Err(HttpError::Connect("HTTP is not scripted".into())))
    }
    fn now(&self) -> OffsetDateTime {
        OffsetDateTime::UNIX_EPOCH
    }
    fn is_dir(&self, _: &Path) -> bool {
        unimplemented!()
    }
    fn is_file(&self, _: &Path) -> bool {
        unimplemented!()
    }
    fn is_executable(&self, _: &Path) -> bool {
        unimplemented!()
    }
    fn is_writable_dir(&self, _: &Path) -> bool {
        unimplemented!()
    }
    fn working_dir(&self) -> &Path {
        unimplemented!()
    }
    fn executable(&self) -> &Path {
        unimplemented!()
    }
    fn exists(&self, _: &Path) -> bool {
        unimplemented!()
    }
    fn read(&self, _: &Path) -> io::Result<Vec<u8>> {
        unimplemented!()
    }
    fn create_dir(&self, _: &Path) -> io::Result<()> {
        unimplemented!()
    }
    fn create_dir_all(&self, _: &Path, _: u32) -> io::Result<()> {
        unimplemented!()
    }
    fn replace(&self, _: &Path, _: &[u8]) -> io::Result<()> {
        unimplemented!()
    }
    fn remove(&self, _: &Path) -> io::Result<()> {
        unimplemented!()
    }
    fn remove_dir_all(&self, _: &Path) -> io::Result<()> {
        unimplemented!()
    }
    fn list_dir(&self, _: &Path) -> io::Result<Vec<OsString>> {
        unimplemented!()
    }
    fn file_id(&self, _: &Path) -> Option<FileId> {
        unimplemented!()
    }
    fn read_from(&self, _: &Path, _: u64, _: usize) -> io::Result<Vec<u8>> {
        unimplemented!()
    }
    fn lock(&self, _: &Path) -> io::Result<LockGuard> {
        unimplemented!()
    }
    fn uid(&self) -> u32 {
        unimplemented!()
    }
    fn pids(&self) -> Vec<u32> {
        unimplemented!()
    }
    fn cmdline(&self, _: u32) -> Option<Vec<Vec<u8>>> {
        unimplemented!()
    }
    fn stat(&self, _: u32) -> Option<ProcStat> {
        unimplemented!()
    }
    fn signal(&self, _: u32, _: Signal) -> Result<(), SignalError> {
        unimplemented!()
    }
    fn monotonic(&self) -> Duration {
        unimplemented!()
    }
    fn sleep(&self, _: Duration) {
        unimplemented!()
    }
    fn os(&self) -> &'static str {
        unimplemented!()
    }
}
