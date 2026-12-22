// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.
//
// PlexSpaces is free software: you can redistribute it and/or modify
// it under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// PlexSpaces is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU Affero General Public License for more details.
//
// You should have received a copy of the GNU Affero General Public License
// along with PlexSpaces. If not, see <https://www.gnu.org/licenses/>.

//! # Per-node runtime directory
//!
//! Owns every host path a Firecracker VM creates: the API socket, the pid file, the process
//! log and the TAP name claims. All of them live under one directory that only the node's
//! user can enter, so no other local user can pre-create, swap or read them, and the code
//! that deletes them can prove it never leaves that directory.
//!
//! ## Layout
//! ```text
//! <root>/                    0700, owned by the node's user
//!   <vm_id>/                 0700, one per VM (vm_id is validated, never a path)
//!     api.sock               Firecracker REST API
//!     firecracker.pid        pid of the Firecracker process
//!     firecracker.log        its stdout and stderr
//!   .taps/<tap_name>         0600, holds the vm_id that owns the TAP name
//! ```
//!
//! ## Design Decisions
//! - Never `/tmp`: [`default_root`] is under `$XDG_RUNTIME_DIR` or the home directory, or is
//!   set explicitly with `PLEXSPACES_FIRECRACKER_RUNTIME_DIR`.
//! - A directory that exists with another owner, a looser mode or as a symlink is refused,
//!   not repaired: the operator must look at why.
//! - Every removal goes through [`RuntimeDir::remove_file_within`], which canonicalizes the
//!   parent and requires it to be inside the root. A symlink planted at the final component
//!   is unlinked, never followed.
//! - Discovery reads only this directory and only entries that pass the same ownership and
//!   mode checks, so a socket dropped elsewhere by another user is never trusted.
//! - The threat model is another local user. A process running as the same user can already
//!   signal and ptrace the node, so races inside the 0700 directory are out of scope.

use std::fs;
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use crate::config::validate_vm_id;
use crate::error::{FirecrackerError, FirecrackerResult};

/// Environment variable that sets the runtime root explicitly.
pub const RUNTIME_DIR_ENV: &str = "PLEXSPACES_FIRECRACKER_RUNTIME_DIR";

const SOCKET_FILE: &str = "api.sock";
const PID_FILE: &str = "firecracker.pid";
const LOG_FILE: &str = "firecracker.log";
/// Starts with a dot so it can never collide with a VM id.
const TAP_CLAIMS_DIR: &str = ".taps";
/// `sockaddr_un.sun_path` is 104 bytes on macOS and 108 on Linux, NUL included.
const MAX_SOCKET_PATH_BYTES: usize = 103;

/// The files of one VM inside the runtime directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VmPaths {
    /// The VM's private directory.
    pub dir: PathBuf,
    /// Firecracker's API socket.
    pub socket: PathBuf,
    /// File holding the Firecracker process id.
    pub pid_file: PathBuf,
    /// File receiving the process's stdout and stderr.
    pub log_file: PathBuf,
}

/// The runtime root resolved from the environment: `PLEXSPACES_FIRECRACKER_RUNTIME_DIR`, else
/// `$XDG_RUNTIME_DIR/plexspaces/firecracker`, else `$HOME/.plexspaces/run/firecracker`.
///
/// # Errors
/// [`FirecrackerError::ConfigurationError`] when none of them is set to an absolute path;
/// there is no fallback to a shared directory.
pub fn default_root() -> FirecrackerResult<PathBuf> {
    resolve_root(|name| std::env::var(name).ok())
}

fn resolve_root(var: impl Fn(&str) -> Option<String>) -> FirecrackerResult<PathBuf> {
    let absolute = |name: &str| var(name).map(PathBuf::from).filter(|p| p.is_absolute());
    if let Some(root) = absolute(RUNTIME_DIR_ENV) {
        return Ok(root);
    }
    if let Some(runtime) = absolute("XDG_RUNTIME_DIR") {
        return Ok(runtime.join("plexspaces").join("firecracker"));
    }
    if let Some(home) = absolute("HOME") {
        return Ok(home.join(".plexspaces").join("run").join("firecracker"));
    }
    Err(FirecrackerError::ConfigurationError(format!(
        "no Firecracker runtime directory: set {RUNTIME_DIR_ENV} to an absolute path"
    )))
}

/// A verified, private directory that holds the runtime files of all VMs of one node.
#[derive(Debug, Clone)]
pub struct RuntimeDir {
    root: PathBuf,
}

impl RuntimeDir {
    /// Opens `root`, creating it with mode 0700 when missing.
    ///
    /// # Errors
    /// [`FirecrackerError::ConfigurationError`] for a relative path,
    /// [`FirecrackerError::InsecureRuntimeDir`] when it exists but is a symlink, not a
    /// directory, owned by someone else or accessible by group or others.
    pub fn open(root: impl AsRef<Path>) -> FirecrackerResult<Self> {
        let root = root.as_ref();
        if !root.is_absolute() {
            return Err(FirecrackerError::ConfigurationError(format!(
                "runtime directory must be an absolute path: {}",
                root.display()
            )));
        }
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(root)?;
        verify_private_dir(root)?;
        // Resolve symlinked ancestors (`/var` on macOS) once, so containment checks compare
        // like with like. The final component was just verified not to be a symlink.
        Ok(Self {
            root: fs::canonicalize(root)?,
        })
    }

    /// Opens the directory named by [`default_root`].
    ///
    /// # Errors
    /// See [`default_root`] and [`RuntimeDir::open`].
    pub fn open_default() -> FirecrackerResult<Self> {
        Self::open(default_root()?)
    }

    /// The canonical root.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The paths of `vm_id`'s files. Does no I/O.
    ///
    /// # Errors
    /// [`FirecrackerError::InvalidId`] for an id that is not `[A-Za-z0-9_-]{1,64}`, and
    /// [`FirecrackerError::ConfigurationError`] when the socket path would not fit in a unix
    /// socket address.
    pub fn vm_paths(&self, vm_id: &str) -> FirecrackerResult<VmPaths> {
        validate_vm_id(vm_id)?;
        let dir = self.root.join(vm_id);
        let socket = dir.join(SOCKET_FILE);
        let socket_len = socket.as_os_str().len();
        if socket_len > MAX_SOCKET_PATH_BYTES {
            return Err(FirecrackerError::ConfigurationError(format!(
                "socket path is {socket_len} bytes, over the {MAX_SOCKET_PATH_BYTES} a unix socket \
                 allows: use a shorter runtime directory or VM id"
            )));
        }
        Ok(VmPaths {
            pid_file: dir.join(PID_FILE),
            log_file: dir.join(LOG_FILE),
            socket,
            dir,
        })
    }

    /// Creates `vm_id`'s private directory (or re-verifies a leftover one) and removes the
    /// socket a crashed run may have left.
    ///
    /// # Errors
    /// Those of [`RuntimeDir::vm_paths`], and [`FirecrackerError::InsecureRuntimeDir`] when
    /// the directory exists but is not private to this user.
    pub fn prepare_vm_dir(&self, vm_id: &str) -> FirecrackerResult<VmPaths> {
        let paths = self.vm_paths(vm_id)?;
        match fs::DirBuilder::new().mode(0o700).create(&paths.dir) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
        verify_private_dir(&paths.dir)?;
        self.remove_file_within(&paths.socket)?;
        Ok(paths)
    }

    /// Records `pid` in the VM's pid file (mode 0600, replacing a stale one).
    ///
    /// # Errors
    /// I/O errors and those of [`RuntimeDir::remove_file_within`].
    pub fn write_pid(&self, paths: &VmPaths, pid: u32) -> FirecrackerResult<()> {
        self.remove_file_within(&paths.pid_file)?;
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&paths.pid_file)?;
        file.write_all(pid.to_string().as_bytes())?;
        Ok(())
    }

    /// The pid recorded for `vm_id`, when the pid file is a regular file owned by this user.
    ///
    /// # Errors
    /// [`FirecrackerError::InvalidId`]; an unreadable or malformed file is `Ok(None)`.
    pub fn read_pid(&self, vm_id: &str) -> FirecrackerResult<Option<u32>> {
        let paths = self.vm_paths(vm_id)?;
        let Ok(meta) = fs::symlink_metadata(&paths.pid_file) else {
            return Ok(None);
        };
        if !meta.file_type().is_file() || meta.uid() != effective_uid() {
            return Ok(None);
        }
        Ok(fs::read_to_string(&paths.pid_file)
            .ok()
            .and_then(|text| text.trim().parse().ok()))
    }

    /// The API socket of `vm_id` when it exists, is a socket (not a symlink or a file) and is
    /// owned by this user inside a private VM directory; `None` otherwise.
    ///
    /// # Errors
    /// [`FirecrackerError::InvalidId`] and the socket-length error of [`RuntimeDir::vm_paths`].
    pub fn trusted_socket(&self, vm_id: &str) -> FirecrackerResult<Option<PathBuf>> {
        let paths = self.vm_paths(vm_id)?;
        if verify_private_dir(&paths.dir).is_err() {
            return Ok(None);
        }
        let Ok(meta) = fs::symlink_metadata(&paths.socket) else {
            return Ok(None);
        };
        let trusted = meta.file_type().is_socket() && meta.uid() == effective_uid();
        Ok(trusted.then_some(paths.socket))
    }

    /// Ids of the VM directories that are valid ids and private to this user. Anything else
    /// in the root (files, symlinks, other users' directories, odd names) is skipped.
    ///
    /// # Errors
    /// I/O errors reading the root.
    pub fn list_vm_ids(&self) -> FirecrackerResult<Vec<String>> {
        let mut ids = Vec::new();
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            // `DirEntry::file_type` does not follow symlinks.
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if validate_vm_id(&name).is_ok() && verify_private_dir(&entry.path()).is_ok() {
                ids.push(name);
            }
        }
        ids.sort();
        Ok(ids)
    }

    /// Removes the file or symlink at `path`, after proving that its parent directory,
    /// resolved through every symlink, is inside the runtime root. A missing file is not an
    /// error. A symlink at `path` itself is unlinked and never followed.
    ///
    /// # Errors
    /// [`FirecrackerError::PathOutsideRuntimeDir`] when the proof fails, or I/O errors.
    pub fn remove_file_within(&self, path: &Path) -> FirecrackerResult<()> {
        let Some(contained) = self.contained(path)? else {
            return Ok(());
        };
        match fs::remove_file(contained) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    /// Removes the files of `vm_id` and then its directory. Never recursive: an unexpected
    /// extra file keeps the directory, which is reported to the caller as an error.
    ///
    /// # Errors
    /// [`FirecrackerError::InvalidId`], [`FirecrackerError::PathOutsideRuntimeDir`] or I/O
    /// errors.
    pub fn remove_vm_dir(&self, vm_id: &str) -> FirecrackerResult<()> {
        let paths = self.vm_paths(vm_id)?;
        for file in [&paths.socket, &paths.pid_file, &paths.log_file] {
            self.remove_file_within(file)?;
        }
        let Some(dir) = self.contained(&paths.dir)? else {
            return Ok(());
        };
        match fs::remove_dir(dir) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    /// Reserves the TAP name `tap` for `vm_id`. Idempotent for the same VM.
    ///
    /// # Errors
    /// [`FirecrackerError::TapNameCollision`] when another VM holds the name.
    pub fn claim_tap(&self, tap: &str, vm_id: &str) -> FirecrackerResult<()> {
        let claims = self.tap_claims_dir()?;
        let claim = claims.join(tap);
        let created = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&claim);
        match created {
            Ok(mut file) => {
                file.write_all(vm_id.as_bytes())?;
                Ok(())
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                let owner = self.tap_owner(&claim)?;
                if owner == vm_id {
                    Ok(())
                } else {
                    Err(FirecrackerError::TapNameCollision {
                        tap: tap.to_string(),
                        vm_id: vm_id.to_string(),
                        owner,
                    })
                }
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Frees the TAP name `tap` if `vm_id` holds it.
    ///
    /// # Errors
    /// I/O errors.
    pub fn release_tap(&self, tap: &str, vm_id: &str) -> FirecrackerResult<()> {
        let claim = self.root.join(TAP_CLAIMS_DIR).join(tap);
        if self.tap_owner(&claim).is_ok_and(|owner| owner == vm_id) {
            self.remove_file_within(&claim)?;
        }
        Ok(())
    }

    fn tap_claims_dir(&self) -> FirecrackerResult<PathBuf> {
        let dir = self.root.join(TAP_CLAIMS_DIR);
        match fs::DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
        verify_private_dir(&dir)?;
        Ok(dir)
    }

    fn tap_owner(&self, claim: &Path) -> FirecrackerResult<String> {
        let meta = fs::symlink_metadata(claim)?;
        if !meta.file_type().is_file() || meta.uid() != effective_uid() {
            return Err(FirecrackerError::InsecureRuntimeDir {
                path: claim.display().to_string(),
                reason: "TAP claim is not a regular file owned by this user".to_string(),
            });
        }
        Ok(fs::read_to_string(claim)?)
    }

    /// `path` with its parent resolved, or `None` when the parent does not exist (there is
    /// nothing to remove). Errors when the resolved parent is not inside the root.
    fn contained(&self, path: &Path) -> FirecrackerResult<Option<PathBuf>> {
        let outside = || FirecrackerError::PathOutsideRuntimeDir(path.display().to_string());
        // `file_name` is `None` for `..` and `/`, so a traversal component never survives.
        let name = path.file_name().ok_or_else(outside)?;
        let parent = path.parent().ok_or_else(outside)?;
        let parent = match fs::canonicalize(parent) {
            Ok(parent) => parent,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        if !parent.starts_with(&self.root) {
            return Err(outside());
        }
        Ok(Some(parent.join(name)))
    }
}

fn effective_uid() -> u32 {
    nix::unistd::geteuid().as_raw()
}

/// Refuses anything but a real directory, owned by this user, with no group or other access.
fn verify_private_dir(path: &Path) -> FirecrackerResult<()> {
    let refuse = |reason: String| FirecrackerError::InsecureRuntimeDir {
        path: path.display().to_string(),
        reason,
    };
    let meta = fs::symlink_metadata(path)?;
    if !meta.file_type().is_dir() {
        return Err(refuse("not a directory (symlinks are refused)".to_string()));
    }
    if meta.uid() != effective_uid() {
        return Err(refuse(format!("owned by uid {}", meta.uid())));
    }
    let mode = meta.mode() & 0o777;
    if mode & 0o077 != 0 {
        return Err(refuse(format!(
            "mode {mode:o} lets other users in, expected 700"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::os::unix::net::UnixListener;

    fn dir() -> (tempfile::TempDir, RuntimeDir) {
        let tmp = tempfile::tempdir().unwrap();
        let runtime = RuntimeDir::open(tmp.path().join("run")).unwrap();
        (tmp, runtime)
    }

    fn mode_of(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn test_root_and_vm_dirs_are_created_private() {
        let (_tmp, runtime) = dir();
        assert_eq!(mode_of(runtime.root()), 0o700);
        let paths = runtime.prepare_vm_dir("vm-1").unwrap();
        assert_eq!(mode_of(&paths.dir), 0o700);
        assert!(paths.socket.starts_with(runtime.root()));
    }

    #[test]
    fn test_nested_missing_parents_are_created_private_too() {
        let tmp = tempfile::tempdir().unwrap();
        let runtime = RuntimeDir::open(tmp.path().join("a").join("b").join("c")).unwrap();
        assert_eq!(mode_of(runtime.root()), 0o700);
        assert_eq!(mode_of(runtime.root().parent().unwrap()), 0o700);
    }

    #[test]
    fn test_open_refuses_a_loose_foreign_or_symlinked_root() {
        let tmp = tempfile::tempdir().unwrap();
        let loose = tmp.path().join("loose");
        fs::create_dir(&loose).unwrap();
        fs::set_permissions(&loose, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(matches!(
            RuntimeDir::open(&loose),
            Err(FirecrackerError::InsecureRuntimeDir { .. })
        ));

        let real = tmp.path().join("real");
        fs::create_dir(&real).unwrap();
        fs::set_permissions(&real, fs::Permissions::from_mode(0o700)).unwrap();
        let link = tmp.path().join("link");
        symlink(&real, &link).unwrap();
        assert!(matches!(
            RuntimeDir::open(&link),
            Err(FirecrackerError::InsecureRuntimeDir { .. })
        ));

        assert!(matches!(
            RuntimeDir::open("relative/dir"),
            Err(FirecrackerError::ConfigurationError(_))
        ));
    }

    #[test]
    fn test_vm_paths_reject_hostile_ids() {
        let (_tmp, runtime) = dir();
        for id in ["../x", "/abs", "a/b", "", "é", &"x".repeat(65), ".."] {
            assert!(
                matches!(
                    runtime.vm_paths(id),
                    Err(FirecrackerError::InvalidId { .. })
                ),
                "{id:?}"
            );
            assert!(
                matches!(
                    runtime.prepare_vm_dir(id),
                    Err(FirecrackerError::InvalidId { .. })
                ),
                "{id:?}"
            );
            assert!(
                matches!(
                    runtime.trusted_socket(id),
                    Err(FirecrackerError::InvalidId { .. })
                ),
                "{id:?}"
            );
        }
    }

    #[test]
    fn test_a_socket_path_too_long_for_a_unix_socket_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let runtime = RuntimeDir::open(tmp.path().join("r".repeat(80))).unwrap();
        assert!(matches!(
            runtime.vm_paths(&"v".repeat(64)),
            Err(FirecrackerError::ConfigurationError(_))
        ));
    }

    #[test]
    fn test_remove_never_leaves_the_runtime_dir() {
        let (tmp, runtime) = dir();
        let outside = tmp.path().join("victim.sock");
        fs::write(&outside, b"keep").unwrap();

        for attempt in [
            runtime.root().join("..").join("victim.sock"),
            outside.clone(),
            PathBuf::from("/"),
            runtime.root().join(".."),
        ] {
            let result = runtime.remove_file_within(&attempt);
            assert!(
                matches!(
                    &result,
                    Err(FirecrackerError::PathOutsideRuntimeDir(path))
                        if *path == attempt.display().to_string()
                ),
                "{}: {result:?}",
                attempt.display()
            );
        }
        assert!(outside.exists());
    }

    #[test]
    fn test_remove_does_not_follow_a_symlinked_directory() {
        let (tmp, runtime) = dir();
        let elsewhere = tmp.path().join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        let victim = elsewhere.join("api.sock");
        fs::write(&victim, b"keep").unwrap();
        symlink(&elsewhere, runtime.root().join("evil")).unwrap();

        let through_link = runtime.root().join("evil").join("api.sock");
        assert!(matches!(
            runtime.remove_file_within(&through_link),
            Err(FirecrackerError::PathOutsideRuntimeDir(_))
        ));
        assert!(victim.exists());
        // The VM directory itself being a symlink is refused before anything is removed.
        assert!(matches!(
            runtime.prepare_vm_dir("evil"),
            Err(FirecrackerError::InsecureRuntimeDir { .. })
        ));
        assert!(victim.exists());
    }

    #[test]
    fn test_remove_unlinks_a_planted_symlink_without_touching_its_target() {
        let (tmp, runtime) = dir();
        let target = tmp.path().join("target");
        fs::write(&target, b"keep").unwrap();
        let paths = runtime.prepare_vm_dir("vm-1").unwrap();
        symlink(&target, &paths.socket).unwrap();

        runtime.remove_file_within(&paths.socket).unwrap();
        assert_eq!(
            fs::symlink_metadata(&paths.socket).unwrap_err().kind(),
            ErrorKind::NotFound
        );
        assert_eq!(fs::read(&target).unwrap(), b"keep");

        // A symlink planted before start-up is cleared the same way.
        symlink(&target, &paths.socket).unwrap();
        runtime.prepare_vm_dir("vm-1").unwrap();
        assert_eq!(
            fs::symlink_metadata(&paths.socket).unwrap_err().kind(),
            ErrorKind::NotFound
        );
        assert_eq!(fs::read(&target).unwrap(), b"keep");
    }

    #[test]
    fn test_removing_a_missing_file_or_directory_is_not_an_error() {
        let (_tmp, runtime) = dir();
        let paths = runtime.vm_paths("never-created").unwrap();
        runtime.remove_file_within(&paths.socket).unwrap();
        runtime.remove_vm_dir("never-created").unwrap();
    }

    #[test]
    fn test_remove_vm_dir_removes_files_then_directory_but_not_strangers() {
        let (_tmp, runtime) = dir();
        let paths = runtime.prepare_vm_dir("vm-1").unwrap();
        runtime.write_pid(&paths, 4242).unwrap();
        fs::write(&paths.log_file, b"log").unwrap();
        assert_eq!(runtime.read_pid("vm-1").unwrap(), Some(4242));
        runtime.remove_vm_dir("vm-1").unwrap();
        assert!(!paths.dir.exists());

        let paths = runtime.prepare_vm_dir("vm-2").unwrap();
        fs::write(paths.dir.join("stranger"), b"x").unwrap();
        assert!(matches!(
            runtime.remove_vm_dir("vm-2"),
            Err(FirecrackerError::IoError(_))
        ));
        assert!(paths.dir.join("stranger").exists());
    }

    #[test]
    fn test_pid_file_is_private_and_a_planted_symlink_is_not_read() {
        let (tmp, runtime) = dir();
        let paths = runtime.prepare_vm_dir("vm-1").unwrap();
        runtime.write_pid(&paths, 7).unwrap();
        assert_eq!(mode_of(&paths.pid_file), 0o600);

        let secret = tmp.path().join("secret");
        fs::write(&secret, b"999").unwrap();
        runtime.remove_file_within(&paths.pid_file).unwrap();
        symlink(&secret, &paths.pid_file).unwrap();
        assert_eq!(runtime.read_pid("vm-1").unwrap(), None);
    }

    #[test]
    fn test_trusted_socket_accepts_only_a_real_socket_in_a_private_dir() {
        let (tmp, runtime) = dir();
        let paths = runtime.prepare_vm_dir("vm-1").unwrap();
        assert_eq!(runtime.trusted_socket("vm-1").unwrap(), None);

        fs::write(&paths.socket, b"not a socket").unwrap();
        assert_eq!(runtime.trusted_socket("vm-1").unwrap(), None);
        fs::remove_file(&paths.socket).unwrap();

        let _listener = UnixListener::bind(&paths.socket).unwrap();
        assert_eq!(
            runtime.trusted_socket("vm-1").unwrap(),
            Some(paths.socket.clone())
        );

        // A symlink to a genuine socket elsewhere is not trusted.
        let outside = tmp.path().join("o.sock");
        let _other = UnixListener::bind(&outside).unwrap();
        let linked = runtime.prepare_vm_dir("vm-2").unwrap();
        symlink(&outside, &linked.socket).unwrap();
        assert_eq!(runtime.trusted_socket("vm-2").unwrap(), None);
    }

    #[test]
    fn test_list_skips_files_symlinks_loose_dirs_and_bad_names() {
        let (tmp, runtime) = dir();
        runtime.prepare_vm_dir("good").unwrap();
        fs::write(runtime.root().join("file"), b"x").unwrap();
        symlink(tmp.path(), runtime.root().join("link")).unwrap();
        let loose = runtime.root().join("loose");
        fs::create_dir(&loose).unwrap();
        fs::set_permissions(&loose, fs::Permissions::from_mode(0o755)).unwrap();
        fs::create_dir(runtime.root().join("not.valid")).unwrap();
        runtime.claim_tap("tap-x", "good").unwrap();

        assert_eq!(runtime.list_vm_ids().unwrap(), vec!["good".to_string()]);
    }

    #[test]
    fn test_tap_claims_detect_collisions_and_release() {
        let (_tmp, runtime) = dir();
        runtime.claim_tap("tap-abc", "vm-1").unwrap();
        runtime.claim_tap("tap-abc", "vm-1").unwrap();
        assert!(matches!(
            runtime.claim_tap("tap-abc", "vm-2"),
            Err(FirecrackerError::TapNameCollision { .. })
        ));
        runtime.release_tap("tap-abc", "vm-2").unwrap();
        assert!(matches!(
            runtime.claim_tap("tap-abc", "vm-2"),
            Err(FirecrackerError::TapNameCollision { .. })
        ));
        runtime.release_tap("tap-abc", "vm-1").unwrap();
        runtime.claim_tap("tap-abc", "vm-2").unwrap();
    }

    #[test]
    fn test_default_root_prefers_explicit_then_xdg_then_home_and_never_tmp() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(k, _)| *k == name)
                    .map(|(_, v)| v.to_string())
            }
        };
        assert_eq!(
            resolve_root(env(&[(RUNTIME_DIR_ENV, "/srv/fc"), ("HOME", "/home/u")])).unwrap(),
            PathBuf::from("/srv/fc")
        );
        assert_eq!(
            resolve_root(env(&[
                ("XDG_RUNTIME_DIR", "/run/user/1"),
                ("HOME", "/home/u")
            ]))
            .unwrap(),
            PathBuf::from("/run/user/1/plexspaces/firecracker")
        );
        assert_eq!(
            resolve_root(env(&[("HOME", "/home/u")])).unwrap(),
            PathBuf::from("/home/u/.plexspaces/run/firecracker")
        );
        assert!(matches!(
            resolve_root(env(&[])),
            Err(FirecrackerError::ConfigurationError(_))
        ));
        // A relative value is not an answer.
        assert!(matches!(
            resolve_root(env(&[(RUNTIME_DIR_ENV, "run"), ("HOME", "rel")])),
            Err(FirecrackerError::ConfigurationError(_))
        ));
    }
}
