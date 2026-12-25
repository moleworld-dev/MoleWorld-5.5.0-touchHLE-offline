/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! Virtual filesystem, or "guest filesystem".
//!
//! This lets us put files and directories where the guest app expects them to
//! be, without constraining the layout of the host filesystem.
//!
//! Most of the filesystem is frozen at the point of creation and can't be
//! modified. The exception is the writeable parts of the app's sandboxed home
//! directory (`Documents` etc).
//!
//! All files in the guest filesystem must have a corresponding file in the host
//! filesystem, or a corresponding file inside a `.ipa` file (ZIP archive) in
//! the host filesystem. Accessing a file requires traversing the guest
//! filesystem's directory structure to find out the host path, or ZIP file
//! member. After that point, the underlying file is accessed directly; there is
//! no virtualization of file I/O.
//!
//! Directories only need a corresponding directory in the host filesystem if
//! they are writeable (i.e. if new files can be created in them).
//!
//! See also [crate::paths], which has paths for host files used by touchHLE.

mod bundle;

pub use bundle::BundleData;

use crate::fs::bundle::{IpaFile, IpaFileRef};
use crate::paths;
use std::collections::HashMap;
use std::fs;
use std::fs::File;
use std::io::{Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

/// [2026-10-04 第八轮 R8-D2] 单实例锁的文件句柄,持有到进程结束(退出或崩溃由系统释放)。
static INSTANCE_LOCK: std::sync::OnceLock<File> = std::sync::OnceLock::new();

/// [2026-10-04 第八轮 R8-D2] 同一存档目录只允许一个游戏进程(用户拍板)。原版前提是 iOS 同一应用只有一个实例;
/// 移植层的沙盒目录固定为 工作目录/touchHLE_sandbox/<bundle id>/,与进程无关:第二个实例启动会清空同一个 tmp、删掉对方
/// 正在写的 .touchhle-tmp,两个实例关窗时又都按各自内存整份写主档与 vip.dat,后写者把先写者的进度整段盖掉(回档/串档)。
/// 受影响的主要是 Windows .bat、Linux 启动脚本和开发用 .command(macOS .app 经 LaunchServices 本来只激活已有实例)。
/// 做法:对 <沙盒>/.touchhle-instance.lock 用 File::try_lock 取独占锁(Unix flock / Windows LockFileEx)。拿不到 → 提示
/// 「已经在运行」并以退出码 3 退出,不碰任何存档;文件系统不支持锁(如部分安卓外部存储)→ 记日志后照常启动,不比原来差。
fn acquire_instance_lock(sandbox: &Path) {
    if let Err(e) = std::fs::create_dir_all(sandbox) {
        log!(
            "[instance] 建沙盒目录 {:?} 失败({}),跳过单实例锁",
            sandbox,
            e
        );
        return;
    }
    let path = sandbox.join(".touchhle-instance.lock");
    let file = match std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&path)
    {
        Ok(f) => f,
        Err(e) => {
            log!(
                "[instance] 打不开单实例锁文件 {:?}({}),照常启动(没有防双开保护)",
                path,
                e
            );
            return;
        }
    };
    match file.try_lock() {
        Ok(()) => {
            let _ = INSTANCE_LOCK.set(file);
        }
        Err(std::fs::TryLockError::WouldBlock) => {
            let msg = "摩尔庄园已经在运行:同一个存档目录正被另一个游戏进程使用。为免两边互相覆盖存档,本次不启动(没有改动任何存档)。请切换到已经打开的游戏窗口。";
            log!("[instance] {}", msg);
            if !crate::options::NO_ERROR_POPUP.load(std::sync::atomic::Ordering::Relaxed) {
                crate::window::show_error_messagebox(None, msg);
            }
            std::process::exit(3);
        }
        Err(std::fs::TryLockError::Error(e)) => {
            log!(
                "[instance] 这个文件系统不支持文件锁({}),照常启动(没有防双开保护)",
                e
            );
        }
    }
}

/// [深扫修 2026-09-11] 原子写([Fs::write_atomic])在宿主同目录使用的隐藏临时文件后缀。
/// 完整文件名形如 `.<目标文件名>.touchhle-tmp`。

/// [2026-10-06 第十轮 R10-B1] 改名覆盖之前先让临时文件的数据落盘——只要求「数据先于改名」这个顺序。
/// 不保证的话,断电/内核崩溃时可能「改名已生效、数据还在缓存里」,目标变成 0 字节或半截;而上一代备份
/// (mole_savebak)恰好是同一时刻刚写的,两份会一起坏。Apple 用 F_BARRIERFSYNC:只插一道写入屏障,
/// 不像 F_FULLFSYNC 那样等磁盘缓存清空,每次存档都做也不卡模拟线程;文件系统不支持时退回 fsync。
/// 其它平台用 fdatasync。
pub(crate) fn sync_before_rename(file: &File) -> std::io::Result<()> {
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        use std::os::unix::io::AsRawFd;
        let fd = file.as_raw_fd();
        if unsafe { libc::fcntl(fd, libc::F_BARRIERFSYNC) } != -1 {
            return Ok(());
        }
        if unsafe { libc::fsync(fd) } == 0 {
            return Ok(());
        }
        return Err(std::io::Error::last_os_error());
    }
    #[cfg(not(any(target_os = "macos", target_os = "ios")))]
    file.sync_data()
}

/// [2026-10-06 第十轮 R10-B1] 宿主侧写一个(准备随后改名就位的)临时文件:写完先按 sync_before_rename 落盘。
pub(crate) fn write_tmp_durable(path: &std::path::Path, data: &[u8]) -> std::io::Result<()> {
    let mut f = File::create(path)?;
    f.write_all(data)?;
    sync_before_rename(&f)
}

/// 宿主文件 `path` 的内容是不是已经和 `data` 一模一样。
pub(crate) fn has_same_content(path: &std::path::Path, data: &[u8]) -> bool {
    fs::metadata(path).is_ok_and(|meta| meta.len() == data.len() as u64)
        && fs::read(path).is_ok_and(|on_disk| on_disk == data)
}

const ATOMIC_WRITE_TMP_SUFFIX: &str = ".touchhle-tmp";

/// The actual location of a file outside the virtual filesystem, e.g. a host
/// file path.
#[derive(Debug)]
enum FileLocation {
    /// Path for a normal file. Can be read or written.
    Path(PathBuf),
    /// Reference to a file inside a `.ipa` file (ZIP archive). Read only.
    IpaFileRef(IpaFileRef),
    /// Name of a resource file bundled with touchHLE. Read only.
    ResourceFilePath(String),
}

#[derive(Debug)]
pub enum FsError {
    AccessDenied,
    AlreadyExist,
    DirectoryNotEmpty,
    DoesNotExist,
    /// Error occured during host side FS operations.
    IoError(#[allow(dead_code)] std::io::Error),
    InvalidParentDir,
    IsDirectory,
    NonexistentParentDir,
    ReadonlyParentDir,
}

#[derive(Debug)]
pub enum FsNodeType {
    File,
    Directory,
}

#[derive(Debug)]
enum FsNode {
    File {
        location: FileLocation,
        writeable: bool,
    },
    Directory {
        children: HashMap<String, FsNode>,
        writeable: Option<PathBuf>,
    },
}
impl FsNode {
    fn from_host_dir(host_path: &Path, writeable: bool) -> Self {
        let mut children = HashMap::new();
        for entry in std::fs::read_dir(host_path).unwrap() {
            let entry = entry.unwrap();
            let kind = entry.file_type().unwrap();
            let host_path = entry.path();
            let name = entry.file_name().into_string().unwrap();

            // There is no support for symlinks within the virtual filesystem,
            // but symlinks aren't uncommon in app bundles, so we treat a
            // symlink as if it were a copy of the file it points to.
            let kind = if kind.is_symlink() {
                std::fs::metadata(&host_path).unwrap().file_type()
            } else {
                kind
            };

            // [深扫修 2026-09-11] 清理原子写残留的隐藏临时文件(见 [Fs::write_atomic])。
            // 根因:进程若恰好死在"写临时文件"与"rename 覆盖"之间,宿主目录会留下
            // `.<名>.touchhle-tmp`;不清理的话下次启动它会作为普通文件出现在 guest 的
            // Documents 视图里(游戏枚举目录时能看到)。目标文件本身此时仍是完整旧版,
            // 所以直接删掉残留即可,不影响任何存档。只对可写的沙盒目录做,bundle 不碰。
            if writeable && kind.is_file() && name.ends_with(ATOMIC_WRITE_TMP_SUFFIX) {
                match std::fs::remove_file(&host_path) {
                    Ok(()) => {
                        log!(
                            "[fs] 启动时清理原子写残留临时文件 {:?}(上次写盘被打断,目标文件仍是完整旧版)",
                            host_path
                        );
                    }
                    Err(e) => {
                        log!("[fs] 无法清理原子写残留临时文件 {:?}: {}", host_path, e);
                    }
                }
                continue;
            }

            if kind.is_file() {
                children.insert(
                    name,
                    FsNode::File {
                        location: FileLocation::Path(host_path),
                        writeable,
                    },
                );
            } else if kind.is_dir() {
                children.insert(name, FsNode::from_host_dir(&host_path, writeable));
            } else {
                panic!("{host_path:?} is not a symlink, file or directory");
            }
        }
        FsNode::Directory {
            children,
            writeable: match writeable {
                true => Some(host_path.to_owned()),
                false => None,
            },
        }
    }

    // Convenience methods for constructing the read-only parts of the initial
    // filesystem layout

    fn dir() -> Self {
        FsNode::Directory {
            children: HashMap::new(),
            writeable: None,
        }
    }
    fn with_child(mut self, name: &str, child: FsNode) -> Self {
        let FsNode::Directory {
            ref mut children,
            writeable: _,
        } = self
        else {
            panic!();
        };
        assert!(children.insert(String::from(name), child).is_none());
        self
    }
    fn bundle_zip_file(file_ref: IpaFileRef) -> Self {
        FsNode::File {
            location: FileLocation::IpaFileRef(file_ref),
            writeable: false,
        }
    }
    fn resource_file(name: String) -> Self {
        FsNode::File {
            location: FileLocation::ResourceFilePath(name),
            writeable: false,
        }
    }
}

// Put well-known paths in the guest filesystem here.

/// Path of the applications directory in the guest filesystem.
pub const APPLICATIONS: &GuestPath = GuestPath::new_const("/var/mobile/Applications");

/// Like [Path] but for the virtual filesystem.
#[repr(transparent)]
#[derive(Debug)]
pub struct GuestPath(str);
impl GuestPath {
    const fn new_const(s: &str) -> &GuestPath {
        unsafe { &*(s as *const str as *const GuestPath) }
    }

    pub fn new<S: AsRef<str> + ?Sized>(s: &S) -> &GuestPath {
        unsafe { &*(s.as_ref() as *const str as *const GuestPath) }
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
    /// Join a path component.
    ///
    /// This should use `AsRef<GuestPath>`, but we can't have a blanket
    /// implementation of `AsRef<GuestPath>` for all `AsRef<str>` types, so we
    /// would have to implement it for everything that can derference to `&str`.
    /// It's easier to just use `&str`.
    ///
    /// Warning! This function should only be used for internal touchHLE
    /// purposes.
    /// For Foundation case, use `[NSString stringByAppendingPathComponent:]`
    pub fn join<P: AsRef<str>>(&self, path: P) -> GuestPathBuf {
        GuestPathBuf::from(format!("{}/{}", self.as_str(), path.as_ref()))
    }

    /// Splits the path into a parent path and a file name.
    pub fn parent_and_file_name(&self) -> Option<(&GuestPath, &str)> {
        // TODO
        assert!(!self.as_str().ends_with('/'));
        // FIXME: this should do the same resolution as `std::path::file_name()`
        let (parent_name, file_name) = self.as_str().rsplit_once('/')?;
        Some((GuestPath::new(parent_name), file_name))
    }

    /// Get the final component of the path.
    pub fn file_name(&self) -> Option<&str> {
        let (_, file_name) = self.parent_and_file_name()?;
        Some(file_name)
    }

    /// Get the parent directory of the path.
    pub fn parent(&self) -> Option<&GuestPath> {
        let (parent_name, _) = self.parent_and_file_name()?;
        Some(parent_name)
    }
}
impl AsRef<GuestPath> for GuestPath {
    fn as_ref(&self) -> &Self {
        self
    }
}
impl AsRef<str> for GuestPath {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}
impl AsRef<GuestPath> for str {
    fn as_ref(&self) -> &GuestPath {
        unsafe { &*(self as *const str as *const GuestPath) }
    }
}
impl ToOwned for GuestPath {
    type Owned = GuestPathBuf;

    fn to_owned(&self) -> GuestPathBuf {
        GuestPathBuf::from(self)
    }
}

/// Like [PathBuf] but for the virtual filesystem.
#[derive(Debug, Clone)]
pub struct GuestPathBuf(String);
impl From<String> for GuestPathBuf {
    fn from(string: String) -> GuestPathBuf {
        GuestPathBuf(string)
    }
}
impl From<&GuestPath> for GuestPathBuf {
    fn from(guest_path: &GuestPath) -> GuestPathBuf {
        guest_path.as_str().to_string().into()
    }
}
impl From<GuestPathBuf> for String {
    fn from(guest_path: GuestPathBuf) -> String {
        guest_path.0
    }
}
impl std::ops::Deref for GuestPathBuf {
    type Target = GuestPath;

    fn deref(&self) -> &GuestPath {
        let s: &str = &self.0;
        s.as_ref()
    }
}
impl AsRef<GuestPath> for GuestPathBuf {
    fn as_ref(&self) -> &GuestPath {
        self
    }
}
impl std::borrow::Borrow<GuestPath> for GuestPathBuf {
    fn borrow(&self) -> &GuestPath {
        self
    }
}

fn apply_path_component<'a>(components: &mut Vec<&'a str>, component: &'a str) {
    match component {
        "" => (),
        "." => (),
        ".." => {
            components.pop();
        }
        _ => components.push(component),
    }
}

/// Resolve a path so that it is absolute and has no `.`, `..` or empty
/// components. The result is a series of zero or more path components forming
/// an absolute path (e.g. `["foo", "bar"]` means `/foo/bar`).
///
/// `relative_to` is the starting point for resolving a relative path, e.g. the
/// current directory. It must be an absolute path. It is optional if `path`
/// is absolute.
pub fn resolve_path<'a>(path: &'a GuestPath, relative_to: Option<&'a GuestPath>) -> Vec<&'a str> {
    log_dbg!("Resolving {:?} relative to {:?}", path, relative_to);

    let mut components = Vec::new();

    if !path.as_str().starts_with('/') {
        let relative_to = relative_to.unwrap().as_str();
        assert!(relative_to.starts_with('/'));
        for component in relative_to.split('/') {
            apply_path_component(&mut components, component);
        }
    }

    for component in path.as_str().split('/') {
        apply_path_component(&mut components, component);
    }

    log_dbg!("=> {:?}", components);

    components
}

/// Like [std::fs::OpenOptions] but for the guest filesystem.
/// TODO: `create_new`.
#[derive(Debug)]
pub struct GuestOpenOptions {
    read: bool,
    write: bool,
    append: bool,
    create: bool,
    truncate: bool,
    exclusive: bool,
}
impl GuestOpenOptions {
    pub fn new() -> GuestOpenOptions {
        GuestOpenOptions {
            read: false,
            write: false,
            append: false,
            create: false,
            truncate: false,
            exclusive: false,
        }
    }
    pub fn read(&mut self) -> &mut Self {
        self.read = true;
        self
    }
    pub fn write(&mut self) -> &mut Self {
        self.write = true;
        self
    }
    pub fn append(&mut self) -> &mut Self {
        self.append = true;
        self
    }
    pub fn create(&mut self) -> &mut Self {
        self.create = true;
        self
    }
    pub fn truncate(&mut self) -> &mut Self {
        self.truncate = true;
        self
    }
    pub fn exclusive(&mut self) -> &mut Self {
        self.exclusive = true;
        self
    }
}

/// Handles host I/O errors by panicking. This is intended specifically for
/// opening files. The assumption is that the guest filesystem contains all the
/// information needed to tell if opening a file should succeed, so if opening
/// the file nonetheless fails, there's either a bug or the user has done
/// something wrong.
fn handle_open_err<T, E: std::fmt::Display, P: std::fmt::Debug>(
    open_result: Result<T, E>,
    host_path: P,
) -> T {
    match open_result {
        Ok(ok) => ok,
        Err(e) => panic!("Unexpected I/O failure when trying to access real path {host_path:?}: {e}. This might indicate that files needed by touchHLE are missing, or were moved while it was running."),
    }
}

/// Like [File] but for the guest filesystem.
#[derive(Debug)]
pub enum GuestFile {
    Directory,
    File(File),
    IpaBundleFile(IpaFile),
    ResourceFile(paths::ResourceFile),
    Socket,
}

impl GuestFile {
    fn from_host_file(file: File) -> GuestFile {
        GuestFile::File(file)
    }

    fn from_ipa_file(file: &IpaFileRef) -> GuestFile {
        GuestFile::IpaBundleFile(file.open())
    }

    fn from_resource_file(file: paths::ResourceFile) -> GuestFile {
        GuestFile::ResourceFile(file)
    }

    fn from_directory() -> GuestFile {
        GuestFile::Directory
    }

    pub fn sync_all(&self) -> std::io::Result<()> {
        match self {
            GuestFile::File(file) => file.sync_all(),
            GuestFile::IpaBundleFile(_) | GuestFile::ResourceFile(_) => Ok(()),
            GuestFile::Directory => {
                log!("Warning: syncing directory as a guest file.");
                Ok(())
            }
            GuestFile::Socket => Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "Sync operation not supported on socket",
            )),
        }
    }
    pub fn set_len(&self, len: u64) -> std::io::Result<()> {
        match self {
            GuestFile::File(file) => file.set_len(len),
            GuestFile::IpaBundleFile(file) => {
                panic!("Attempt to resize a read-only file: {file:?}")
            }
            GuestFile::ResourceFile(file) => {
                panic!("Attempt to resize a read-only file: {file:?}")
            }
            GuestFile::Directory => panic!("Attempt to resize a directory as a guest file"),
            _ => unimplemented!(),
        }
    }

    pub fn stream_len(&mut self) -> std::io::Result<u64> {
        // TODO: Remove if standard stream_len ever gets stabilized.
        let old_position = self.stream_position()?;
        let len = self.seek(std::io::SeekFrom::End(0))?;
        self.seek(std::io::SeekFrom::Start(old_position))?;
        Ok(len)
    }

    pub fn is_seekable(&self) -> bool {
        // Due to legacy directory iteration support, directories are seekable
        // https://stackoverflow.com/questions/65911066/what-does-lseek-mean-for-a-directory-file-descriptor
        !matches!(self, GuestFile::Socket)
    }
}

impl Read for GuestFile {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            GuestFile::File(file) => file.read(buf),
            GuestFile::IpaBundleFile(file) => file.read(buf),
            GuestFile::ResourceFile(file) => file.get().read(buf),
            GuestFile::Directory => Err(std::io::Error::new(
                std::io::ErrorKind::IsADirectory,
                "Attempt to read from a directory as a guest file",
            )),
            _ => unimplemented!(),
        }
    }
}

impl Write for GuestFile {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            GuestFile::File(file) => file.write(buf),
            GuestFile::IpaBundleFile(file) => {
                panic!("Attempt to write to a read-only file: {file:?}")
            }
            GuestFile::ResourceFile(file) => {
                panic!("Attempt to write to a read-only file: {file:?}")
            }
            GuestFile::Directory => panic!("Attempt to write to a directory as a guest file"),
            _ => unimplemented!(),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            GuestFile::File(file) => file.flush(),
            GuestFile::IpaBundleFile(file) => Err(std::io::Error::new(
                std::io::ErrorKind::ReadOnlyFilesystem,
                format!("Attempt to flush a read-only file: {file:?}"),
            )),
            GuestFile::ResourceFile(file) => {
                panic!("Attempt to flush a read-only file: {file:?}")
            }
            GuestFile::Directory => panic!("Attempt to flush a directory as a guest file"),
            _ => unimplemented!(),
        }
    }
}

impl Seek for GuestFile {
    fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> {
        match self {
            GuestFile::File(file) => file.seek(pos),
            GuestFile::IpaBundleFile(file) => file.seek(pos),
            GuestFile::ResourceFile(file) => file.get().seek(pos),
            GuestFile::Directory => {
                // Note: directories as supposed to be seekable on iOS! https://stackoverflow.com/questions/65911066/what-does-lseek-mean-for-a-directory-file-descriptor
                // As far as I can (f)tell, apps are really not using that
                // properly and returning -1 on fseek/ftell is fine.
                // TODO: implement seeking properly and return "cookie" values
                log!("Warning: Seeking a directory as a guest file!");
                Err(std::io::Error::new(
                    std::io::ErrorKind::IsADirectory,
                    "Attempt to seek a directory as a guest file",
                ))
            }
            _ => unimplemented!(),
        }
    }
}

/// The type that owns the guest filesystem and provides accessors for it.
#[derive(Debug)]
pub struct Fs {
    root: FsNode,
    working_directory: GuestPathBuf,
    home_directory: GuestPathBuf,
}
impl Fs {
    /// Construct a filesystem containing a home directory for the app, its
    /// bundle and documents, and the bundled shared libraries. Returns the new
    /// filesystem and the guest path of the bundle.
    ///
    /// The `bundle_dir_name` argument will be used as the name of the bundle
    /// directory in the guest filesystem, and must end in `.app`.
    /// This allows the host directory for the bundle to be renamed from its
    /// original name without confusing the app. Supposedly Apple does something
    /// similar when executing iOS apps on modern Macs.
    ///
    /// The `bundle_id` argument should be some value that uniquely identifies
    /// the app. This will be used to construct the host path for the app's
    /// sandbox directory, where documents can be stored. A directory will be
    /// created at that path if it does not already exist.
    ///
    /// `read_only_mode` can be used when the app won't actually be run, just
    /// just inspected (e.g. to retrieve display name and icon), so no user data
    /// directories are required and no sandbox directory will be created on the
    /// host.
    pub fn new(
        app_bundle: BundleData,
        bundle_dir_name: String,
        bundle_id: &str,
        read_only_mode: bool,
    ) -> (Fs, GuestPathBuf) {
        const FAKE_UUID: &str = "00000000-0000-0000-0000-000000000000";

        let home_directory = APPLICATIONS.join(FAKE_UUID);
        let working_directory = GuestPathBuf::from("/".to_string());

        let bundle_guest_path = home_directory.join(&bundle_dir_name);

        // [2026-10-05] 联机模式用单独的沙盒 `<bundle id>-online`(见 paths::sandbox_dir),在这里定一次。
        if !read_only_mode && paths::decide_online_sandbox(bundle_id) {
            log!("[fs] 联机模式:存档放在单独的联机沙盒 {:?},不碰单机存档", paths::sandbox_dir(bundle_id));
        }

        // [2026-10-04 第八轮 R8-D2] 单实例锁:必须在建目录、清 tmp、删原子写残留之前取到(见 acquire_instance_lock)。
        if !read_only_mode {
            acquire_instance_lock(&paths::sandbox_dir(bundle_id));
        }

        let directories = ["Documents", "Library", "tmp"];
        let host_path_directories = directories.map(|dir| {
            if !read_only_mode {
                let path = paths::sandbox_dir(bundle_id).join(dir);
                if dir == "tmp" {
                    // We clean temporary directory for current app at startup.
                    // This is no-op if directory doesn't exist.
                    match std::fs::remove_dir_all(&path) {
                        Ok(_) => {}
                        Err(e) => {
                            log_dbg!(
                                "Unable to clean tmp host folder {:?} at startup: {}",
                                path,
                                e
                            );
                        }
                    }
                }
                if let Err(e) = std::fs::create_dir_all(&path) {
                    panic!("Could not create documents directory for app at {path:?}: {e:?}");
                }
                Some(path)
            } else {
                None
            }
        });

        if !read_only_mode {
            // Special case: Some apps may create save files at
            // Library/Preferences at the start, thus presence of that
            // directory is expected
            // [MoleWorld 2026-09-16] 真机应用容器里 Library/Caches 同样开箱就有:游戏内置的 TalkingData 等 SDK
            // 直接往 Library/Caches/.talkingdata_ga_* 原子写文件、不先建目录,少了它每次都报 DoesNotExist。
            // [同步上游 0.3.0 2026-10-03] 上游 6d4ebddd/f233bc78 在这之后另加了一段单独建 Library/Caches
            // 的代码(理由同上:有些应用默认缓存目录已存在),与本循环重复,已删去。上游那段带的待办
            // (以后想办法清理缓存目录)照搬在此:
            // TODO: figure out a way to clean caches
            for sub in ["Preferences", "Caches"] {
                let path = paths::sandbox_dir(bundle_id).join("Library").join(sub);
                if let Err(e) = std::fs::create_dir_all(&path) {
                    panic!("Could not create documents sub-directory for app at {path:?}: {e:?}");
                }
            }
        }

        // Some Free Software libraries are bundled with touchHLE.
        use paths::DYLIBS_DIR;
        let usr_lib = FsNode::dir()
            .with_child(
                "libgcc_s.1.dylib",
                FsNode::resource_file(format!("{DYLIBS_DIR}/libgcc_s.1.dylib")),
            )
            .with_child(
                // symlink
                "libstdc++.6.dylib",
                FsNode::resource_file(format!("{DYLIBS_DIR}/libstdc++.6.0.9.dylib")),
            )
            .with_child(
                "libstdc++.6.0.9.dylib",
                FsNode::resource_file(format!("{DYLIBS_DIR}/libstdc++.6.0.9.dylib")),
            )
            .with_child(
                "libz.1.2.3.dylib",
                FsNode::resource_file(format!("{DYLIBS_DIR}/libz.1.2.3.dylib")),
            )
            .with_child(
                // symlink
                "libz.1.dylib",
                FsNode::resource_file(format!("{DYLIBS_DIR}/libz.1.2.3.dylib")),
            )
            .with_child(
                // symlink
                "libz.dylib",
                FsNode::resource_file(format!("{DYLIBS_DIR}/libz.1.2.3.dylib")),
            )
            .with_child(
                // symlink
                "libz.1.1.3.dylib",
                FsNode::resource_file(format!("{DYLIBS_DIR}/libz.1.2.3.dylib")),
            )
            .with_child(
                "libsqlite3.dylib",
                FsNode::resource_file(format!("{DYLIBS_DIR}/libsqlite3.dylib")),
            )
            .with_child(
                // symlink
                "libsqlite3.0.dylib",
                FsNode::resource_file(format!("{DYLIBS_DIR}/libsqlite3.dylib")),
            )
            .with_child(
                "libxml2.2.dylib",
                FsNode::resource_file(format!("{DYLIBS_DIR}/libxml2.2.dylib")),
            )
            .with_child(
                // symlink
                "libxml2.dylib",
                FsNode::resource_file(format!("{DYLIBS_DIR}/libxml2.2.dylib")),
            )
            .with_child(
                // symlink
                "libxml2.2.7.8.dylib",
                FsNode::resource_file(format!("{DYLIBS_DIR}/libxml2.2.dylib")),
            );

        let mut app_dir_children = HashMap::new();
        app_dir_children.insert(bundle_dir_name, app_bundle.into_fs_node());
        for (dir, host_path) in directories.iter().zip(host_path_directories.iter()) {
            if let Some(host_path) = host_path {
                app_dir_children.insert(
                    dir.to_string(),
                    FsNode::from_host_dir(host_path, /* writeable: */ true),
                );
            }
        }

        let root = FsNode::dir()
            .with_child(
                "var",
                FsNode::dir().with_child(
                    "mobile",
                    FsNode::dir().with_child(
                        "Applications",
                        FsNode::dir().with_child(
                            FAKE_UUID,
                            FsNode::Directory {
                                children: app_dir_children,
                                writeable: None,
                            },
                        ),
                    ),
                ),
            )
            .with_child("usr", FsNode::dir().with_child("lib", usr_lib));

        log_dbg!("Initial filesystem layout: {:#?}", root);

        let fs = Fs {
            root,
            working_directory,
            home_directory,
        };
        assert!(fs.lookup_node(&bundle_guest_path).is_some());
        (fs, bundle_guest_path)
    }

    /// Create a fake filesystem (see [crate::Environment::new_without_app]).
    pub fn new_fake_fs() -> Fs {
        Fs {
            root: FsNode::dir(),
            working_directory: GuestPathBuf::from(String::new()),
            home_directory: GuestPathBuf::from(String::new()),
        }
    }

    /// Get the absolute path of the guest app's (sandboxed) home directory.
    pub fn home_directory(&self) -> &GuestPath {
        &self.home_directory
    }

    /// Get the absolute path of the current working directory. The resulting
    /// path may be invalid if the directory was moved or deleted.
    pub fn working_directory(&self) -> &GuestPath {
        &self.working_directory
    }

    /// Attempts to change the working directory.
    pub fn change_working_directory(&mut self, new_path: &GuestPath) -> Result<&GuestPath, ()> {
        let resolved = resolve_path(new_path, Some(&self.working_directory));
        if !matches!(
            self.lookup_node_inner(&resolved),
            Some(FsNode::Directory { .. })
        ) {
            return Err(());
        }
        let new_path = if resolved.is_empty() {
            String::from("/")
        } else {
            let mut new_path = String::with_capacity(resolved.iter().map(|c| c.len() + 1).sum());
            for component in resolved {
                new_path.push('/');
                new_path.push_str(component);
            }
            new_path
        };
        self.working_directory = GuestPathBuf::from(new_path);
        Ok(&self.working_directory)
    }

    /// [Self::lookup_node] with a pre-resolved path.
    fn lookup_node_inner(&self, resolved_path_components: &[&str]) -> Option<&FsNode> {
        let mut node = &self.root;
        for component in resolved_path_components {
            let FsNode::Directory {
                children,
                writeable: _,
            } = node
            else {
                return None;
            };
            node = children.get(*component)?
        }
        Some(node)
    }

    /// Get the node at a given path, if it exists.
    fn lookup_node(&self, path: &GuestPath) -> Option<&FsNode> {
        let components = resolve_path(path, Some(&self.working_directory));
        // [MoleWorld 宽屏] wide 模式下:整屏底图 `X.png` 若同目录存在宽版 `X_wide.png`(且自身非 _wide),
        // 透明重定向到宽版 → open/is_file/贴图加载全用宽图(cocos2d 按贴图实际尺寸建 sprite,故宽贴图=宽 sprite
        // 居中铺满宽屏)。宽版不存在→回落原图。4:3 默认 is_widescreen()=false,整块跳过、零开销零回归。
        if crate::window::is_widescreen() {
            if let Some((&last, parents)) = components.split_last() {
                if let Some(stem) = last.strip_suffix(".png") {
                    if !stem.ends_with("_wide") {
                        let wide_last = format!("{stem}_wide.png");
                        let mut wide: Vec<&str> = parents.to_vec();
                        wide.push(wide_last.as_str());
                        if let Some(n) = self.lookup_node_inner(&wide) {
                            if matches!(n, FsNode::File { .. }) {
                                return Some(n);
                            }
                        }
                    }
                }
            }
        }
        self.lookup_node_inner(&components)
    }

    /// Get the parent of the node at a given path, if it exists, and return it
    /// together with the final path component. This is an alternative to
    /// [Self::lookup_node] useful when writing to a file, where it might not
    /// exist yet (but its parent directory does).
    fn lookup_parent_node(&mut self, path: &GuestPath) -> Option<(&mut FsNode, String)> {
        let components = resolve_path(path, Some(&self.working_directory));
        let (&final_component, parent_components) = components.split_last()?;

        let mut parent = &mut self.root;
        for &component in parent_components {
            let FsNode::Directory {
                children,
                writeable: _,
            } = parent
            else {
                return None;
            };
            parent = children.get_mut(component)?
        }

        Some((parent, final_component.to_string()))
    }

    /// Like [Path::exists] but for the guest filesystem.
    pub fn exists(&self, path: &GuestPath) -> bool {
        self.lookup_node(path).is_some()
    }

    /// Returns access information about the file/directory at the path
    /// (exists, read, write, execute)
    pub fn access(&self, path: &GuestPath) -> (bool, bool, bool, bool) {
        match self.lookup_node(path) {
            None => (false, false, false, false),
            Some(node) => match node {
                FsNode::File {
                    location: _,
                    writeable,
                } => (true, true, *writeable, false),
                FsNode::Directory {
                    children: _,
                    writeable,
                } => (true, true, writeable.is_some(), true),
            },
        }
    }

    /// Like [Path::is_file] but for the guest filesystem.
    pub fn is_file(&self, path: &GuestPath) -> bool {
        matches!(self.lookup_node(path), Some(FsNode::File { .. }))
    }

    /// Like [Path::is_dir] but for the guest dirsystem.
    pub fn is_dir(&self, path: &GuestPath) -> bool {
        matches!(self.lookup_node(path), Some(FsNode::Directory { .. }))
    }

    pub fn modified(&self, path: &GuestPath) -> Result<i64, ()> {
        // TODO: error handling
        let node = self.lookup_node(path).ok_or(())?;
        match node {
            FsNode::File { location, .. } => match location {
                // Note: the returned time is consistent with 'Date' and 'Time'
                // of files inside IPA archive as reported by 7-zip.
                // But it can be few hours off in comparison with modification
                // time reported by NSFileModificationDate for app bundle files
                // and changes if system timezone changes and apps gets
                // re-installed!
                // This shouldn't be a big problem as we're always assuming
                // GMT in the codebase right now.
                // TODO: double check that when we support different timezones
                FileLocation::IpaFileRef(ipa_file_ref) => {
                    Ok(ipa_file_ref.get_last_modified().into())
                }
                FileLocation::Path(path) => {
                    // TODO: account for the current timezone, here it's in GMT
                    fs::metadata(path)
                        .and_then(|m| m.modified())
                        .map(|t| {
                            t.duration_since(UNIX_EPOCH)
                                .unwrap()
                                .as_secs()
                                .try_into()
                                .unwrap()
                        })
                        .map_err(|_| ())
                }
                _ => unimplemented!(),
            },
            _ => unimplemented!(),
        }
    }

    pub fn size(&self, path: &GuestPath) -> Result<u64, ()> {
        // TODO: error handling
        let node = self.lookup_node(path).ok_or(())?;
        match node {
            FsNode::File { location, .. } => match location {
                FileLocation::IpaFileRef(ipa_file_ref) => Ok(ipa_file_ref.get_size()),
                FileLocation::Path(path) => {
                    fs::metadata(path).map(|meta| meta.len()).map_err(|_| ())
                }
                _ => unimplemented!(),
            },
            _ => unimplemented!(),
        }
    }

    /// Get an iterator over the names of files/directories in a directory.
    pub fn enumerate<P: AsRef<GuestPath>>(
        &self,
        path: P,
    ) -> Result<impl Iterator<Item = &str>, ()> {
        let Some(FsNode::Directory { children, .. }) = self.lookup_node(path.as_ref()) else {
            return Err(());
        };
        Ok(children.keys().map(|name| name.as_str()))
    }

    /// Similar to [Fs::enumerate], but also returns fs node type.
    pub fn enumerate_with_types<P: AsRef<GuestPath>>(
        &self,
        path: P,
    ) -> Result<impl Iterator<Item = (&str, FsNodeType)>, ()> {
        let Some(FsNode::Directory { children, .. }) = self.lookup_node(path.as_ref()) else {
            return Err(());
        };
        Ok(children.iter().map(|(name, node)| {
            (
                name.as_str(),
                match node {
                    FsNode::File { .. } => FsNodeType::File,
                    FsNode::Directory { .. } => FsNodeType::Directory,
                },
            )
        }))
    }

    /// Recursively list the paths of files/directories in a directory.
    /// The base path (`path`) is not included in the returned paths.
    pub fn enumerate_recursive<P: AsRef<GuestPath>>(
        &self,
        path: P,
    ) -> Result<Vec<GuestPathBuf>, ()> {
        let Some(FsNode::Directory { children, .. }) = self.lookup_node(path.as_ref()) else {
            return Err(());
        };

        let mut paths = Vec::new();
        let mut component_stack: Vec<&str> = Vec::new();
        let mut iterator_stack = vec![children.iter()];

        loop {
            let current_iterator = iterator_stack.last_mut().unwrap();
            if let Some((next_component, next_node)) = current_iterator.next() {
                component_stack.push(next_component);
                paths.push(GuestPathBuf::from(component_stack.join("/")));
                if let FsNode::Directory { children, .. } = next_node {
                    iterator_stack.push(children.iter());
                } else {
                    component_stack.pop();
                }
            } else {
                iterator_stack.pop();
                if component_stack.pop().is_none() {
                    break;
                }
            }
        }
        assert!(component_stack.is_empty() && iterator_stack.is_empty());

        Ok(paths)
    }

    /// Like [std::fs::read] but for the guest filesystem.
    pub fn read<P: AsRef<GuestPath>>(&self, path: P) -> Result<Vec<u8>, ()> {
        let mut file = self.open(path.as_ref())?;
        let mut result = Vec::new();
        file.read_to_end(&mut result).map_err(|_| ())?;
        Ok(result)
    }

    /// Like [std::fs::write] but for the guest filesystem.
    pub fn write<P: AsRef<GuestPath>>(&mut self, path: P, data: &[u8]) -> Result<(), FsError> {
        let mut options = GuestOpenOptions::new();
        options.write().create().truncate();
        self.open_with_options(path, options)?
            .write_all(data)
            .map_err(FsError::IoError)
    }

    /// [深扫修 2026-09-11] 原子写:`writeToFile:atomically:YES` /
    /// `writeToFile:options:NSDataWritingAtomic` 的真实语义。
    ///
    /// 根因:原来所有写盘都走 [Self::write] = `O_TRUNC` 打开后 `write_all`,
    /// "先截断再写"。进程恰好死在截断与写入之间(关终端 SIGHUP、强退、断电、
    /// 磁盘满)会留下 0 字节/残缺文件。摩尔庄园读到残缺的 userinfo.dat 会在
    /// checkUserinfoMd5: 崩溃或走反作弊删档分支(连 map.dat 一起删),map.dat
    /// 残缺会 resetUserGameData 整档清空;偏好 plist 残缺会让 isEncrypt 读成 NO
    /// 而每次启动 exit(0)。真机 iOS 靠 NSDataWritingAtomic 天然防住,这是移植层退化。
    ///
    /// 做法:解析出目标的宿主真实路径 → 在宿主同目录写隐藏临时文件
    /// `.<名>.touchhle-tmp` → `std::fs::rename` 覆盖目标。同卷 rename 在
    /// macOS/Linux/Android/iOS 上是原子的,Windows 上是 MoveFileExW
    /// (REPLACE_EXISTING),读者只会看到完整旧版或完整新版。
    /// - 目标 guest 节点不存在时补建(与 [Self::open_with_options] 创建新文件一致)。
    /// - 刻意不复用 [Self::rename]:那样临时文件会短暂出现在 guest 目录视图里,临时文件
    ///   只应存在于宿主侧。([复核修 2026-09-16] 原先另一条理由"rename 内部有 `assert!`/
    ///   `unimplemented!`"已随 FS-01 失效,rename 现在所有失败都返回 Err。)
    /// - 刻意不调 `sync_all`:Apple 平台上它是 F_FULLFSYNC,每次几十毫秒且跑在模拟
    ///   线程上,岛上节拍落盘一次写 6 个文件会明显卡顿;防进程被杀 rename 已足够。
    ///   残余风险:断电/内核崩溃时未落盘的新数据可能丢失(但一般仍是完整旧版)。
    /// - rename 失败(例如 Windows 上目标正被打开)时回落到旧的非原子写,保证不比
    ///   修复前更差。启动时残留临时文件由 [FsNode::from_host_dir] 清理。
    pub fn write_atomic<P: AsRef<GuestPath>>(
        &mut self,
        path: P,
        data: &[u8],
    ) -> Result<(), FsError> {
        let path = path.as_ref();

        let (parent_node, file_name) = self
            .lookup_parent_node(path)
            .ok_or(FsError::DoesNotExist)?;
        let FsNode::Directory {
            children,
            writeable: dir_host_path,
        } = parent_node
        else {
            return Err(FsError::NonexistentParentDir);
        };

        // 解析目标的宿主路径;记下是否需要补建 guest 节点。
        let (target_host_path, need_new_node): (PathBuf, bool) = match children.get(&file_name) {
            Some(FsNode::File {
                location,
                writeable,
            }) => {
                if !*writeable {
                    log!("Warning: attempt to write to read-only file {:?}", path);
                    return Err(FsError::AccessDenied);
                }
                match location {
                    FileLocation::Path(host_path) => (host_path.clone(), false),
                    FileLocation::IpaFileRef(_) | FileLocation::ResourceFilePath(_) => {
                        log!("Warning: attempt to write to read-only file {:?}", path);
                        return Err(FsError::AccessDenied);
                    }
                }
            }
            Some(FsNode::Directory { .. }) => return Err(FsError::IsDirectory),
            None => {
                let Some(dir_host_path) = dir_host_path else {
                    log!(
                        "Warning: attempt to create file at path {:?}, but directory is read-only",
                        path
                    );
                    return Err(FsError::AccessDenied);
                };
                if file_name.chars().any(std::path::is_separator) {
                    log!(
                        "Warning: attempt to create file at path {:?}, but filename contains a path separator",
                        path
                    );
                    return Err(FsError::AccessDenied);
                }
                (dir_host_path.join(&file_name), true)
            }
        };

        // [2026-12-24 省电] 内容没变就不重写,只把修改时间改到现在(mole_reflow 靠它确认存过盘)。每次存档都会把偏好设置
        // 原样再写一遍,岛上每次落盘的 8 份侧档多半只变一两份,而每写一份都要在主线程上等数据落盘。
        if !need_new_node && has_same_content(&target_host_path, data) {
            let touched = File::options()
                .write(true)
                .open(&target_host_path)
                .and_then(|file| file.set_modified(std::time::SystemTime::now()));
            if touched.is_ok() {
                crate::mole_savebak::before_replace(&target_host_path);
                return Ok(());
            }
        }

        let tmp_host_path =
            target_host_path.with_file_name(format!(".{}{}", file_name, ATOMIC_WRITE_TMP_SUFFIX));

        // 1) 写临时文件(create+truncate 的是临时文件,目标完全不动)。
        // [2026-10-06 第十轮 R10-B1] 写完先落盘再改名(见 sync_before_rename)。
        let tmp_result = write_tmp_durable(&tmp_host_path, data);

        let final_result = match tmp_result {
            Ok(()) => {
                // [2026-10-04 第八轮 R8-D1] 覆盖主村主档之前,把盘上当前那份(合格才留)存为上一代备份(见 mole_savebak)。
                crate::mole_savebak::before_replace(&target_host_path);
                // 2) 同目录 rename 覆盖目标 = 原子替换。
                match fs::rename(&tmp_host_path, &target_host_path) {
                    Ok(()) => Ok(()),
                    Err(e) => {
                        // [2026-09-16 黄金岛审查修] rename 失败**不再**回落成「File::create 截断目标再写」。
                        // 原因:rename 失败时目标还是完好的旧版本,而截断重写一旦中途再失败(磁盘满、被
                        // 杀进程),好档就变成 0 字节或半截 —— 这正是 write_atomic 要防的事,回落把它亲手
                        // 做了一遍。同目录 rename 在正常情况下不会失败(跨设备不可能),真失败了说明环境
                        // 已经异常,此时「保住旧档 + 报错」永远优于「赌一把重写」。
                        // 调用方(save_island_*、GameData 存档等)看到 Err 会记日志并跳过本次落盘,
                        // 下一个节拍会再试,不丢数据。
                        log!(
                            "[fs] 原子写 rename {:?} -> {:?} 失败({}),目标保持原样未改动(不回落截断重写)",
                            tmp_host_path,
                            target_host_path,
                            e
                        );
                        let _ = fs::remove_file(&tmp_host_path);
                        Err(e)
                    }
                }
            }
            Err(e) => {
                // 临时文件都写不出来(磁盘满等):目标保持完整旧版,返回失败。
                log!(
                    "[fs] 原子写临时文件 {:?} 失败({}),目标 {:?} 保持原样未改动",
                    tmp_host_path,
                    e,
                    target_host_path
                );
                let _ = fs::remove_file(&tmp_host_path);
                Err(e)
            }
        };

        if let Err(e) = final_result {
            return Err(FsError::IoError(e));
        }

        // 3) 目标原本不存在:补建 guest 节点,之后 open/exists 才能看到它。
        if need_new_node {
            log_dbg!(
                "Created file at path {:?} (host path: {:?}) via atomic write",
                path,
                target_host_path
            );
            children.insert(
                file_name,
                FsNode::File {
                    location: FileLocation::Path(target_host_path),
                    writeable: true,
                },
            );
        }
        Ok(())
    }

    /// Like [File::open] but for the guest filesystem.
    #[allow(dead_code)]
    pub fn open<P: AsRef<GuestPath>>(&self, path: P) -> Result<GuestFile, ()> {
        // it would be nice to delegate to self.open_with_options, but
        // currently it wants a mutable reference to self
        let node = self.lookup_node(path.as_ref()).ok_or(())?;
        match node {
            FsNode::File { location, .. } => match location {
                FileLocation::Path(host_path) => {
                    let host_file = handle_open_err(File::open(host_path), host_path);
                    Ok(GuestFile::from_host_file(host_file))
                }
                FileLocation::IpaFileRef(file) => Ok(GuestFile::from_ipa_file(file)),
                FileLocation::ResourceFilePath(name) => {
                    let resource_file = handle_open_err(paths::ResourceFile::open(name), name);
                    Ok(GuestFile::from_resource_file(resource_file))
                }
            },
            FsNode::Directory { .. } => Err(()),
        }
    }

    /// [扫描修 2026-09-16] FS-01:所有失败都返回 `Err`,不再 panic,失败时 guest 目录树不留痕迹。
    ///
    /// 原实现有三处崩溃点:源文件只读 `assert!`、源是目录 `unimplemented!`、目标已存在但只读
    /// `assert!`;目标不存在时还会先经 [Self::open_with_options] 建一个空文件占位,宿主建文件失败
    /// 走 handle_open_err 直接 panic,宿主 rename 失败则把这个 0 字节占位文件留在目标路径上。
    /// 原版 -[ASIHTTPRequest handleStreamComplete]@0x2ac86e 等 9 处经 NSFileManager
    /// moveItemAtPath:toPath:error: 走到这里,它们判断失败看的是 NSError 而不是返回值,残留的空文件
    /// 会被下载缓存当成已下载的内容读回去。
    ///
    /// 现在照 [Self::write_atomic] 的做法:目标不在 guest 树里时直接算出宿主路径,宿主 rename 成功后
    /// 才摘源节点、补目标节点;任何一步失败都原样返回错误,guest 树不动。成功路径的最终状态和原实现
    /// 一致(源节点摘掉,目标节点指向目标宿主路径,writeable)。
    pub fn rename<P: AsRef<GuestPath> + Copy>(&mut self, from: P, to: P) -> Result<(), FsError> {
        // [复核修 2026-09-16] FS-01 返修:源节点改用不带宽屏重定向的 lookup_node_inner 解析。
        // lookup_node 在宽屏模式下会把 `X.png` 透明换成同目录的 `X_wide.png`,而下面摘源节点用的
        // lookup_parent_node 没有这层重定向:宿主上搬走的是 X_wide.png,guest 树里摘掉的却是 X.png,
        // 两个节点都失效,之后再打开会在 handle_open_err 里 panic。移动属于写操作,必须操作精确路径;
        // 4:3 默认下两者本来就等价,行为不变。放在单独块里,让对 self 的不可变借用在块尾明确结束。
        let from_host_path = {
            let from_components = resolve_path(from.as_ref(), Some(&self.working_directory));
            let from_node = self
                .lookup_node_inner(&from_components)
                .ok_or(FsError::DoesNotExist)?;
            match from_node {
                FsNode::File {
                    location: from_location,
                    writeable: from_writeable,
                } => {
                    let FileLocation::Path(from_host_path) = from_location else {
                        return Err(FsError::IsDirectory);
                    };
                    if !*from_writeable {
                        log!(
                            "[fs] 移动 {:?} 失败:源文件只读(应用包内文件)",
                            from.as_ref()
                        );
                        return Err(FsError::AccessDenied);
                    }
                    // TODO: avoid copy?
                    from_host_path.clone()
                }
                FsNode::Directory { .. } => {
                    // 游戏里 9 处 moveItemAtPath: 调用都只移动下载临时文件,没有移动目录的需求;
                    // 真要支持需要连同子树里每个节点的宿主路径一起改,先按失败返回。
                    log!(
                        "[fs] 移动 {:?} 失败:暂不支持移动目录,返回错误",
                        from.as_ref()
                    );
                    return Err(FsError::IsDirectory);
                }
            }
        };

        // 目标的宿主路径;need_new_node = guest 树里还没有目标节点,宿主 rename 成功后要补建。
        // 不再先建空文件占位(见函数说明)。
        let (to_host_path, need_new_node): (PathBuf, bool) = {
            let (parent_node, file_name) = self
                .lookup_parent_node(to.as_ref())
                .ok_or(FsError::DoesNotExist)?;
            let FsNode::Directory {
                children,
                writeable: dir_host_path,
            } = parent_node
            else {
                return Err(FsError::NonexistentParentDir);
            };
            match children.get(&file_name) {
                Some(FsNode::File {
                    location,
                    writeable,
                }) => {
                    if !*writeable {
                        log!(
                            "[fs] 移动到 {:?} 失败:目标文件只读(应用包内文件)",
                            to.as_ref()
                        );
                        return Err(FsError::AccessDenied);
                    }
                    match location {
                        FileLocation::Path(host_path) => (host_path.clone(), false),
                        FileLocation::IpaFileRef(_) | FileLocation::ResourceFilePath(_) => {
                            log!(
                                "[fs] 移动到 {:?} 失败:目标文件只读(应用包内文件)",
                                to.as_ref()
                            );
                            return Err(FsError::AccessDenied);
                        }
                    }
                }
                Some(FsNode::Directory { .. }) => return Err(FsError::IsDirectory),
                None => {
                    let Some(dir_host_path) = dir_host_path else {
                        log!(
                            "[fs] 移动到 {:?} 失败:目标所在目录只读",
                            to.as_ref()
                        );
                        return Err(FsError::AccessDenied);
                    };
                    if file_name.chars().any(std::path::is_separator) {
                        log!(
                            "[fs] 移动到 {:?} 失败:文件名里含路径分隔符",
                            to.as_ref()
                        );
                        return Err(FsError::AccessDenied);
                    }
                    (dir_host_path.join(&file_name), true)
                }
            }
        };

        // rename(2) 语义:源和目标是同一个文件时什么都不做、直接成功。原实现在这种情况下宿主 rename
        // 成功后会把源节点(也就是目标节点)从 guest 树里摘掉,文件在 guest 视图里凭空消失。
        if from_host_path == to_host_path {
            return Ok(());
        }

        if let Err(e) = fs::rename(&from_host_path, &to_host_path) {
            log!(
                "[fs] 移动 {:?} -> {:?} 失败:宿主 {:?} -> {:?} 报错 {},guest 目录树未改动",
                from.as_ref(),
                to.as_ref(),
                from_host_path,
                to_host_path,
                e
            );
            return Err(FsError::IoError(e));
        }

        // 宿主已移动成功:摘掉源节点。源节点刚查到过,它的父目录一定在;这里仍用 if let 兜底不 panic。
        if let Some((FsNode::Directory { children, .. }, component)) =
            self.lookup_parent_node(from.as_ref())
        {
            children.remove(&component);
        }
        // 目标原本不在 guest 树里:补建节点,之后 open/exists 才能看到它(与 write_atomic 一致)。
        if need_new_node {
            if let Some((FsNode::Directory { children, .. }, file_name)) =
                self.lookup_parent_node(to.as_ref())
            {
                children.insert(
                    file_name,
                    FsNode::File {
                        location: FileLocation::Path(to_host_path),
                        writeable: true,
                    },
                );
            }
        }
        Ok(())
    }

    /// Like [File::options] but for the guest filesystem.
    pub fn open_with_options<P: AsRef<GuestPath>>(
        &mut self,
        path: P,
        options: GuestOpenOptions,
    ) -> Result<GuestFile, FsError> {
        let GuestOpenOptions {
            read,
            write,
            append,
            create,
            truncate,
            exclusive,
        } = options;
        assert!((!truncate && !create) || write || append);

        let path = path.as_ref();

        let (parent_node, new_filename) =
            self.lookup_parent_node(path).ok_or(FsError::DoesNotExist)?;
        let FsNode::Directory {
            children,
            writeable: dir_host_path,
        } = parent_node
        else {
            return Err(FsError::NonexistentParentDir);
        };

        // Open an existing file if possible
        if let Some(existing_file) = children.get(&new_filename) {
            if create && exclusive {
                // TODO: This should also return an error if the last
                // component is a symlink, but the FS currently doesn't
                // have symlinks
                return Err(FsError::AlreadyExist);
            }
            match existing_file {
                &FsNode::File {
                    ref location,
                    writeable,
                } => {
                    if !writeable && (append || write) {
                        log!("Warning: attempt to write to read-only file {:?}", path);
                        return Err(FsError::AccessDenied);
                    }
                    match location {
                        FileLocation::Path(host_path) => {
                            let file = handle_open_err(
                                File::options()
                                    .read(read)
                                    .write(write)
                                    .append(append)
                                    .create(false)
                                    .truncate(truncate)
                                    .open(host_path),
                                host_path,
                            );
                            return Ok(GuestFile::File(file));
                        }
                        FileLocation::IpaFileRef(file) => {
                            assert!(!(writeable || append || write));
                            return Ok(GuestFile::from_ipa_file(file));
                        }
                        FileLocation::ResourceFilePath(name) => {
                            assert!(!(writeable || append || write));
                            let resource_file =
                                handle_open_err(paths::ResourceFile::open(name), name);
                            return Ok(GuestFile::from_resource_file(resource_file));
                        }
                    }
                }
                FsNode::Directory { .. } => {
                    if write {
                        return Err(FsError::IsDirectory);
                    } else {
                        return Ok(GuestFile::from_directory());
                    }
                }
            }
        };

        // Create a new file otherwise
        if !create {
            return Err(FsError::DoesNotExist);
        }

        let Some(dir_host_path) = dir_host_path else {
            log!(
                "Warning: attempt to create file at path {:?}, but directory is read-only",
                path
            );
            return Err(FsError::AccessDenied);
        };

        for c in new_filename.chars() {
            if std::path::is_separator(c) {
                panic!("Attempt to create file at path {path:?}, but filename contains path separator character {c:?}!");
            }
        }

        let host_path = dir_host_path.join(&new_filename);

        let file = handle_open_err(
            File::options()
                .read(read)
                .write(write)
                .append(append)
                .create(create)
                .truncate(truncate)
                .open(&host_path),
            &host_path,
        );
        log_dbg!(
            "Created file at path {:?} (host path: {:?})",
            path,
            host_path
        );
        children.insert(
            new_filename,
            FsNode::File {
                location: FileLocation::Path(host_path),
                writeable: true,
            },
        );
        Ok(GuestFile::File(file))
    }

    /// Removes a file or a directory. If the node is a directory, it must be
    /// empty.
    pub fn remove<P: AsRef<GuestPath>>(&mut self, path: P) -> Result<(), FsError> {
        let path = path.as_ref();

        let (parent_node, node_name) = self
            .lookup_parent_node(path)
            .ok_or(FsError::NonexistentParentDir)?;

        // Parent directory is not a directory
        let FsNode::Directory {
            children,
            writeable: dir_writeable,
        } = parent_node
        else {
            return Err(FsError::InvalidParentDir);
        };

        if !dir_writeable.is_some() {
            log!("Warning: attempt to delete file or directroy at path {:?}, but parent directory is read-only", path);
            return Err(FsError::ReadonlyParentDir);
        };

        let Some(node) = children.get(&node_name) else {
            // There is no file/directory with this name
            return Err(FsError::DoesNotExist);
        };

        match node {
            FsNode::File {
                location,
                writeable,
            } => {
                // Read-only files can't be removed. (This is probably not
                // correct, but it is safer for now.)
                if !writeable {
                    return Err(FsError::AccessDenied);
                }

                let host_path = match location {
                    FileLocation::Path(host_path) => host_path,
                    FileLocation::IpaFileRef(_) | FileLocation::ResourceFilePath(_) => panic!(),
                };

                // [扫描修 2026-09-16] F2-02:宿主删除失败不再经 handle_open_err 直接 panic。
                // guest 目录树只在启动时建一次,运行中宿主文件被外部删掉(玩家手删存档)后 guest 节点还在;
                // 原版 -[GameData resetUserGameData]、-[WrapperManager deleteFile:] 都是先 fileExistsAtPath:
                // 判 YES 再删,宿主于是回 NotFound。调用方要的"文件不在了"已经成立,只是 guest 视图过期,
                // 所以按成功处理并同步摘掉节点。其余失败(无权限、被占用)返回 IoError 且保留节点,
                // 由 unlink/remove 回 -1、NSFileManager 回 NO,和真机删不掉文件时一致。
                match std::fs::remove_file(host_path) {
                    Ok(()) => {
                        log_dbg!(
                            "Deleted file at path {:?} (host path: {:?})",
                            path,
                            host_path
                        );
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        log!(
                            "[fs] 删除 {:?} 时宿主文件 {:?} 已不存在(运行中被外部删除),同步移除 guest 节点",
                            path,
                            host_path
                        );
                    }
                    Err(e) => {
                        log!(
                            "[fs] 删除 {:?} 失败:宿主文件 {:?} 报错 {},保留 guest 节点",
                            path,
                            host_path,
                            e
                        );
                        return Err(FsError::IoError(e));
                    }
                }
                // [2026-10-04 第八轮收尾] 游戏删掉主村主档(坏档删档 / 重新开始 / 换号)时清掉上一代备份(见 mole_savebak)。
                crate::mole_savebak::on_main_save_removed(host_path);
            }
            FsNode::Directory {
                children,
                writeable,
            } => {
                // Directory is not empty
                if !children.is_empty() {
                    return Err(FsError::DirectoryNotEmpty);
                }
                // Read-only directories can't be removed. (This is probably not
                // correct, but it is safer for now.)
                let Some(host_path) = writeable else {
                    return Err(FsError::AccessDenied);
                };

                // [扫描修 2026-09-16] F2-02:同上。宿主目录已不存在 → 同步摘掉 guest 节点;其余失败
                // (无权限,或宿主目录里有启动后才出现、guest 看不到的文件)返回 IoError 且保留节点。
                match std::fs::remove_dir(host_path) {
                    Ok(()) => {
                        log_dbg!(
                            "Deleted directory at path {:?} (host path: {:?})",
                            path,
                            host_path
                        );
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        log!(
                            "[fs] 删除目录 {:?} 时宿主目录 {:?} 已不存在(运行中被外部删除),同步移除 guest 节点",
                            path,
                            host_path
                        );
                    }
                    Err(e) => {
                        log!(
                            "[fs] 删除目录 {:?} 失败:宿主目录 {:?} 报错 {},保留 guest 节点",
                            path,
                            host_path,
                            e
                        );
                        return Err(FsError::IoError(e));
                    }
                }
            }
        }

        children.remove(&node_name).unwrap();

        Ok(())
    }

    /// Like [std::fs::create_dir_all] but for the guest filesystem.
    pub fn create_dir_all<P: AsRef<GuestPath>>(&mut self, path: P) -> Result<(), FsError> {
        let path = path.as_ref();
        assert!(path.as_str().starts_with('/'));
        // TODO: use GuestPathBuf push() once implemented
        let mut tmp_vec = vec![""];
        let components = resolve_path(path, None);
        for component in components {
            tmp_vec.push(component);
            let res = self.create_dir(GuestPathBuf::from(tmp_vec.join("/")));
            match res {
                Ok(_) | Err(FsError::AlreadyExist) => {}
                _ => return res,
            }
        }
        Ok(())
    }

    /// Like [std::fs::create_dir] but for the guest filesystem.
    pub fn create_dir<P: AsRef<GuestPath>>(&mut self, path: P) -> Result<(), FsError> {
        let path = path.as_ref();

        let (parent_node, new_dir_name) = self
            .lookup_parent_node(path)
            .ok_or(FsError::NonexistentParentDir)?;

        // Parent directory is not a directory
        let FsNode::Directory {
            children,
            writeable: dir_host_path,
        } = parent_node
        else {
            return Err(FsError::InvalidParentDir);
        };

        // There's already a file/directory with this name
        if children.contains_key(&new_dir_name) {
            return Err(FsError::AlreadyExist);
        }

        let Some(dir_host_path) = dir_host_path else {
            log!("Warning: attempt to create directory at path {:?}, but parent directory is read-only", path);
            return Err(FsError::ReadonlyParentDir);
        };

        for c in new_dir_name.chars() {
            if std::path::is_separator(c) {
                panic!("Attempt to create directory at path {path:?}, but directory name contains path separator character {c:?}!");
            }
        }

        let host_path = dir_host_path.join(&new_dir_name);

        // [扫描修 2026-09-16] FS-03:宿主建目录失败不再经 handle_open_err 直接 panic,与 71601f6(F2-02)
        // 删除失败的处理对称。原版 -[SDImageCache init]@0x51b7be、+[TMLocalFile createSubPath:subPath:]@0x5628fc
        // 等 42 处经 NSFileManager createDirectoryAtPath:… 走到这里,宿主失败(目录无权限、磁盘满、运行中父目录
        // 被外部删掉)时应当回 NO,而不是整个模拟器崩溃。错误尽量归到调用方已经会处理的变体上
        // (libc mkdir 只认 AlreadyExist/NonexistentParentDir/ReadonlyParentDir,其余走 unimplemented!):
        // - AlreadyExists:guest 目录树只在启动时建一次,宿主上的同名项是运行中被外部建出来的(例如 iOS 上
        //   文件 App 往 Documents 里建文件夹)。按"guest 视图过期"处理:把宿主现状补进 guest 树,再返回
        //   guest 树本来就会给出的 AlreadyExist(create_dir_all 视为已存在继续往下建,mkdir 回 EEXIST)。
        //   补目录用启动建树同一个 [FsNode::from_host_dir],下次启动本来也会这样把它扫进来。
        // - NotFound:宿主父目录运行中被外部删掉 → NonexistentParentDir(mkdir 回 ENOENT)。
        // - PermissionDenied:宿主父目录不可写 → ReadonlyParentDir(mkdir 回 EACCES)。
        // - 其余(磁盘满等)→ IoError。
        // 除 AlreadyExists 补的是宿主上真实存在的项外,失败时都不插入 guest 节点。
        match std::fs::create_dir(&host_path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                match std::fs::metadata(&host_path) {
                    Ok(meta) if meta.is_dir() => {
                        log!(
                            "[fs] 创建目录 {:?} 时宿主目录 {:?} 已存在(运行中被外部创建),同步补进 guest 目录树",
                            path,
                            host_path
                        );
                        children.insert(new_dir_name, FsNode::from_host_dir(&host_path, true));
                    }
                    Ok(meta) if meta.is_file() => {
                        log!(
                            "[fs] 创建目录 {:?} 失败:宿主上已有同名文件 {:?}(运行中被外部创建),同步补进 guest 目录树",
                            path,
                            host_path
                        );
                        children.insert(
                            new_dir_name,
                            FsNode::File {
                                location: FileLocation::Path(host_path),
                                writeable: true,
                            },
                        );
                    }
                    _ => {
                        log!(
                            "[fs] 创建目录 {:?} 失败:宿主 {:?} 已存在但不是普通文件或目录,guest 目录树未改动",
                            path,
                            host_path
                        );
                    }
                }
                return Err(FsError::AlreadyExist);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                log!(
                    "[fs] 创建目录 {:?} 失败:宿主父目录已不存在(运行中被外部删除),宿主路径 {:?} 报错 {}",
                    path,
                    host_path,
                    e
                );
                return Err(FsError::NonexistentParentDir);
            }
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                log!(
                    "[fs] 创建目录 {:?} 失败:宿主路径 {:?} 无权限({})",
                    path,
                    host_path,
                    e
                );
                return Err(FsError::ReadonlyParentDir);
            }
            Err(e) => {
                log!(
                    "[fs] 创建目录 {:?} 失败:宿主路径 {:?} 报错 {}",
                    path,
                    host_path,
                    e
                );
                return Err(FsError::IoError(e));
            }
        }
        log_dbg!(
            "Created directory at path {:?} (host path: {:?})",
            path,
            host_path
        );
        children.insert(
            new_dir_name,
            FsNode::Directory {
                children: HashMap::new(),
                writeable: Some(host_path),
            },
        );
        Ok(())
    }
}
