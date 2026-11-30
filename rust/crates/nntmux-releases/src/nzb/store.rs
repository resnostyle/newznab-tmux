//! NZB files on disk, as `NzbService` lays them out: `{base}/{guid[0]}/{guid[1]}/.../{guid}.nzb.gz`,
//! written to a temporary sibling and renamed into place.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use flate2::Compression;
use flate2::write::GzEncoder;

/// `NzbService::buildNzbPath()` caps the split at 32 levels.
const MAX_SPLIT_LEVELS: u32 = 32;

/// Directories are created 02775 (setgid, group-writable), as PHP does.
const DIRECTORY_MODE: u32 = 0o2775;
/// `chmod($path, 0777)` after the file is in place, as PHP does.
const FILE_MODE: u32 = 0o777;
/// `gzopen(..., 'wb7')`.
const GZIP_LEVEL: u32 = 7;

#[derive(Debug, Clone)]
pub struct NzbStore {
    base: PathBuf,
    split_level: u32,
}

impl NzbStore {
    #[must_use]
    pub fn new(base: impl Into<PathBuf>, split_level: u32) -> Self {
        Self {
            base: base.into(),
            split_level,
        }
    }

    /// The directory a release's NZB belongs in, created when missing.
    pub fn directory_for(&self, guid: &str) -> io::Result<PathBuf> {
        ensure_directory(&self.base, true)?;
        let mut directory = self.base.clone();
        for level in 0..self.split_level.min(MAX_SPLIT_LEVELS) {
            let Some(byte) = guid.as_bytes().get(level as usize) else {
                break;
            };
            directory.push(char::from(*byte).to_string());
            ensure_directory(&directory, false)?;
        }
        Ok(directory)
    }

    /// Final path of a release's NZB, without creating anything.
    #[must_use]
    pub fn final_path(&self, guid: &str) -> PathBuf {
        let mut path = self.base.clone();
        for level in 0..self.split_level.min(MAX_SPLIT_LEVELS) {
            let Some(byte) = guid.as_bytes().get(level as usize) else {
                break;
            };
            path.push(char::from(*byte).to_string());
        }
        path.push(format!("{guid}.nzb.gz"));
        path
    }

    /// Starts a gzip-compressed temporary file for a release's NZB.
    pub fn begin(&self, guid: &str) -> io::Result<TempNzb> {
        let final_path = self.final_path(guid);
        self.directory_for(guid)?;
        let (temp_path, file) = create_temporary(&final_path)?;
        Ok(TempNzb {
            encoder: Some(GzEncoder::new(file, Compression::new(GZIP_LEVEL))),
            temp_path,
            final_path,
        })
    }
}

/// A temporary NZB being written. Dropping it without [`TempNzb::commit`] deletes the file.
#[derive(Debug)]
pub struct TempNzb {
    encoder: Option<GzEncoder<File>>,
    temp_path: PathBuf,
    final_path: PathBuf,
}

impl TempNzb {
    pub fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
        match self.encoder.as_mut() {
            Some(encoder) => encoder.write_all(bytes),
            None => Err(io::Error::other("NZB already committed")),
        }
    }

    /// Finishes the gzip stream, moves the file into place and sets its mode.
    pub fn commit(mut self) -> io::Result<PathBuf> {
        let encoder = self
            .encoder
            .take()
            .ok_or_else(|| io::Error::other("NZB already committed"))?;
        let file = encoder.finish()?;
        file.sync_all()?;
        drop(file);
        fs::rename(&self.temp_path, &self.final_path)?;
        fs::set_permissions(&self.final_path, fs::Permissions::from_mode(FILE_MODE))?;
        Ok(self.final_path.clone())
    }

    #[must_use]
    pub fn temp_path(&self) -> &Path {
        &self.temp_path
    }
}

impl Drop for TempNzb {
    /// After a successful commit the temporary name no longer exists, so this is a no-op.
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.temp_path);
    }
}

fn ensure_directory(path: &Path, recursive: bool) -> io::Result<()> {
    if path.is_dir() {
        return Ok(());
    }
    if recursive {
        fs::create_dir_all(path)?;
    } else {
        fs::create_dir(path)?;
    }
    fs::set_permissions(path, fs::Permissions::from_mode(DIRECTORY_MODE))
}

/// `{final}.tmp.{pid}.{12 hex}`, created exclusively so two writers never share a name.
fn create_temporary(final_path: &Path) -> io::Result<(PathBuf, File)> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    let pid = std::process::id();
    let mut attempt = 0u128;
    loop {
        let suffix = format!("{:012x}", (nanos ^ (attempt << 48)) & 0xffff_ffff_ffff);
        let mut name = final_path.as_os_str().to_owned();
        name.push(format!(".tmp.{pid}.{suffix}"));
        let temp_path = PathBuf::from(name);
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o666)
            .open(&temp_path)
        {
            Ok(file) => return Ok((temp_path, file)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists && attempt < 8 => attempt += 1,
            Err(err) => return Err(err),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn scratch(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("nntmux-nzb-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        path
    }

    #[test]
    fn the_path_is_sharded_by_the_first_guid_characters() {
        let store = NzbStore::new("/var/nzb/", 2);
        assert_eq!(
            store.final_path("abcdef12-0000"),
            PathBuf::from("/var/nzb/a/b/abcdef12-0000.nzb.gz")
        );
    }

    #[test]
    fn a_zero_split_level_keeps_every_nzb_in_the_base_directory() {
        let store = NzbStore::new("/var/nzb/", 0);
        assert_eq!(
            store.final_path("abc"),
            PathBuf::from("/var/nzb/abc.nzb.gz")
        );
    }

    #[test]
    fn a_committed_nzb_is_gzip_compressed_and_in_place() {
        let base = scratch("commit");
        let store = NzbStore::new(&base, 1);
        let mut temp = store.begin("g-1").expect("begin");
        temp.write_all(b"<nzb/>").expect("write");
        let temp_path = temp.temp_path().to_path_buf();
        let final_path = temp.commit().expect("commit");

        assert_eq!(final_path, base.join("g").join("g-1.nzb.gz"));
        assert!(!temp_path.exists());
        let mut text = String::new();
        flate2::read::GzDecoder::new(File::open(&final_path).expect("open"))
            .read_to_string(&mut text)
            .expect("gunzip");
        assert_eq!(text, "<nzb/>");
        let mode = fs::metadata(&final_path)
            .expect("stat")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o777);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn an_uncommitted_nzb_leaves_nothing_behind() {
        let base = scratch("drop");
        let store = NzbStore::new(&base, 1);
        let mut temp = store.begin("h-1").expect("begin");
        temp.write_all(b"partial").expect("write");
        let temp_path = temp.temp_path().to_path_buf();
        drop(temp);
        assert!(!temp_path.exists());
        assert!(!base.join("h").join("h-1.nzb.gz").exists());
        let _ = fs::remove_dir_all(&base);
    }
}
