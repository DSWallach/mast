//! `GetSpaceContextProfile` / `SaveSpaceContextProfile`: read and save a Space's `<space root>/.mast/AGENTS.md` and `<space root>/.mast/context.toml`.
//! Each file is replaced atomically (temp file + rename); a save of both files
//! is not atomic across the pair, though both are validated before either is
//! written. Files that cannot be previewed faithfully (over the size limit or
//! not valid UTF-8) are read-only: the reply flags them and saves are refused.
//! Both methods forward via `targetDeviceId` to the device hosting the Space.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use mast_proto::context_profile::{
    ContextProfileFileWrite, DiagnosticSeverity, GetSpaceContextProfileParams, ProfileDiagnostic,
    SaveSpaceContextProfileParams, SpaceContextProfileFiles,
};
use mast_rpc::{RpcError, RpcReply, methods, parse_params};
use sha2::{Digest, Sha256};

use crate::context_profile::{AGENTS_FILE, MAX_FILE_BYTES, PROFILE_DIR, PROFILE_FILE};

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format_digest(hasher.finalize())
}

fn sha256_file(path: &Path) -> std::io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    std::io::copy(&mut file, &mut hasher)?;
    Ok(format_digest(hasher.finalize()))
}

fn format_digest(digest: impl AsRef<[u8]>) -> String {
    let bytes = digest.as_ref();
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

struct ReadEntry {
    text: String,
    exists: bool,
    hash: Option<String>,
    read_only: bool,
}

fn read_profile_file(
    dir: &Path,
    filename: &str,
    diag_name: &str,
    diagnostics: &mut Vec<ProfileDiagnostic>,
) -> ReadEntry {
    let path = dir.join(filename);
    let meta = match std::fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return ReadEntry {
                text: String::new(),
                exists: false,
                hash: None,
                read_only: false,
            };
        }
        Err(err) => {
            diagnostics.push(ProfileDiagnostic {
                severity: DiagnosticSeverity::Error,
                file: diag_name.to_owned(),
                line: 0,
                message: format!("could not stat file: {err}"),
            });
            return ReadEntry {
                text: String::new(),
                exists: false,
                hash: None,
                read_only: false,
            };
        }
    };
    if !meta.is_file() {
        diagnostics.push(ProfileDiagnostic {
            severity: DiagnosticSeverity::Error,
            file: diag_name.to_owned(),
            line: 0,
            message: "expected a regular file (symlinks and directories are ignored)".to_owned(),
        });
        return ReadEntry {
            text: String::new(),
            exists: false,
            hash: None,
            read_only: false,
        };
    }
    let mut bytes = Vec::new();
    let read_result = std::fs::File::open(&path)
        .and_then(|file| file.take(MAX_FILE_BYTES as u64 + 1).read_to_end(&mut bytes));
    if let Err(err) = read_result {
        diagnostics.push(ProfileDiagnostic {
            severity: DiagnosticSeverity::Error,
            file: diag_name.to_owned(),
            line: 0,
            message: format!("could not read file: {err}"),
        });
        return ReadEntry {
            text: String::new(),
            exists: false,
            hash: None,
            read_only: false,
        };
    }
    let truncated = bytes.len() > MAX_FILE_BYTES;
    if truncated {
        diagnostics.push(ProfileDiagnostic {
            severity: DiagnosticSeverity::Warning,
            file: diag_name.to_owned(),
            line: 0,
            message: format!(
                "file is over {MAX_FILE_BYTES} bytes; only the first {MAX_FILE_BYTES} are read"
            ),
        });
        bytes.truncate(MAX_FILE_BYTES);
    }
    // Hash the actual full file when not truncated; when truncated, stream-hash
    // the file in O(1) memory so saving an untouched preview cannot clobber disk.
    let hash = if truncated {
        sha256_file(&path).ok()
    } else {
        Some(sha256_hex(&bytes))
    };
    let lossy = std::str::from_utf8(&bytes).is_err();
    if lossy {
        diagnostics.push(ProfileDiagnostic {
            severity: DiagnosticSeverity::Warning,
            file: diag_name.to_owned(),
            line: 0,
            message: "file is not valid UTF-8; shown read-only".to_owned(),
        });
    }
    ReadEntry {
        text: String::from_utf8_lossy(&bytes).into_owned(),
        exists: true,
        hash,
        read_only: truncated || lossy,
    }
}

pub(crate) fn read_space_files(
    space_id: &str,
    space_root: &Path,
) -> Result<SpaceContextProfileFiles, RpcError> {
    if !space_root.is_dir() {
        return Err(RpcError::Failed(
            "Space root directory is unavailable".into(),
        ));
    }
    let dir = space_root.join(PROFILE_DIR);
    let mut diagnostics = Vec::new();
    match std::fs::symlink_metadata(&dir) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => {
            diagnostics.push(ProfileDiagnostic {
                severity: DiagnosticSeverity::Error,
                file: PROFILE_DIR.to_owned(),
                line: 0,
                message: "`.mast` is not a regular directory (symlinks are ignored)".to_owned(),
            });
            return Ok(SpaceContextProfileFiles {
                space_id: space_id.to_owned(),
                diagnostics,
                ..Default::default()
            });
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(SpaceContextProfileFiles {
                space_id: space_id.to_owned(),
                ..Default::default()
            });
        }
        Err(err) => {
            return Err(RpcError::Failed(format!(
                "Could not inspect .mast directory: {err}"
            )));
        }
    }
    let agents = read_profile_file(&dir, AGENTS_FILE, "agents", &mut diagnostics);
    let profiles = read_profile_file(&dir, PROFILE_FILE, "context.toml", &mut diagnostics);
    Ok(SpaceContextProfileFiles {
        space_id: space_id.to_owned(),
        agents_md: agents.text,
        agents_exists: agents.exists,
        agents_hash: agents.hash,
        agents_read_only: agents.read_only,
        context_toml: profiles.text,
        context_toml_exists: profiles.exists,
        context_toml_hash: profiles.hash,
        context_toml_read_only: profiles.read_only,
        diagnostics,
    })
}

struct PendingWrite<'a> {
    filename: &'static str,
    write: &'a ContextProfileFileWrite,
    /// Already matches disk verbatim (idempotent retry); no write needed.
    skip: bool,
}

fn validate_write<'a>(
    dir: &Path,
    filename: &'static str,
    write: &'a ContextProfileFileWrite,
) -> Result<PendingWrite<'a>, RpcError> {
    if write.text.len() > MAX_FILE_BYTES {
        return Err(RpcError::BadParams(format!(
            "{filename} is {} bytes; the limit is {MAX_FILE_BYTES} bytes",
            write.text.len()
        )));
    }
    let path = dir.join(filename);
    let (current_matches, current_hash) = match std::fs::symlink_metadata(&path) {
        Ok(meta) if meta.is_file() => {
            let mut prefix = Vec::new();
            std::fs::File::open(&path)
                .and_then(|file| {
                    file.take(MAX_FILE_BYTES as u64 + 1)
                        .read_to_end(&mut prefix)
                })
                .map_err(|err| RpcError::Failed(format!("Could not read {filename}: {err}")))?;
            if prefix.len() > MAX_FILE_BYTES {
                return Err(RpcError::Failed(format!(
                    "Refusing to write {filename}: it is over {MAX_FILE_BYTES} bytes and was only previewed"
                )));
            } else if std::str::from_utf8(&prefix).is_err() {
                return Err(RpcError::Failed(format!(
                    "Refusing to write {filename}: it is not valid UTF-8 and was only previewed lossily"
                )));
            } else {
                let matches = prefix == write.text.as_bytes();
                let hash = sha256_hex(&prefix);
                (matches, Some(hash))
            }
        }
        Ok(_) => {
            return Err(RpcError::Failed(format!(
                "Refusing to write {filename}: target is a symlink or directory"
            )));
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => (false, None),
        Err(err) => {
            return Err(RpcError::Failed(format!(
                "Could not inspect {filename}: {err}"
            )));
        }
    };
    if current_matches {
        return Ok(PendingWrite {
            filename,
            write,
            skip: true,
        });
    }
    if current_hash != write.expected_hash {
        return Err(RpcError::Failed(format!(
            "{filename} changed on disk since it was loaded. Reload before saving."
        )));
    }
    Ok(PendingWrite {
        filename,
        write,
        skip: false,
    })
}

struct TempGuard(Option<PathBuf>);

impl Drop for TempGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn write_atomic(dir: &Path, filename: &str, bytes: &[u8]) -> Result<(), RpcError> {
    let target = dir.join(filename);
    let temp_path = dir.join(format!(".mast-profile-{}.tmp", uuid::Uuid::new_v4()));
    let mut guard = TempGuard(Some(temp_path.clone()));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp_path)
        .map_err(|err| {
            RpcError::Failed(format!("Could not create temp file for {filename}: {err}"))
        })?;
    file.write_all(bytes)
        .and_then(|_| file.flush())
        .and_then(|_| file.sync_all())
        .map_err(|err| RpcError::Failed(format!("Could not write {filename}: {err}")))?;
    std::fs::rename(&temp_path, &target)
        .map_err(|err| RpcError::Failed(format!("Could not replace {filename}: {err}")))?;
    guard.0 = None;
    Ok(())
}

pub(crate) fn save_space_files(
    space_root: &Path,
    params: &SaveSpaceContextProfileParams,
) -> Result<SpaceContextProfileFiles, RpcError> {
    if !space_root.is_dir() {
        return Err(RpcError::Failed(
            "Space root directory is unavailable".into(),
        ));
    }
    if params.agents_md.is_none() && params.context_toml.is_none() {
        return Err(RpcError::BadParams(
            "Nothing to save: provide agentsMd or contextToml".into(),
        ));
    }
    let dir = space_root.join(PROFILE_DIR);
    let mut dir_exists = false;
    match std::fs::symlink_metadata(&dir) {
        Ok(meta) if meta.is_dir() => dir_exists = true,
        Ok(_) => {
            return Err(RpcError::Failed(
                "Refusing to write into `.mast`: it is a symlink or file, not a directory".into(),
            ));
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(RpcError::Failed(format!(
                "Could not inspect .mast directory: {err}"
            )));
        }
    }
    // Validate every requested file before writing any of them.
    let mut pending = Vec::new();
    if let Some(write) = params.agents_md.as_ref() {
        pending.push(validate_write(&dir, AGENTS_FILE, write)?);
    }
    if let Some(write) = params.context_toml.as_ref() {
        pending.push(validate_write(&dir, PROFILE_FILE, write)?);
    }
    if pending.iter().any(|item| !item.skip) {
        if !dir_exists {
            std::fs::create_dir(&dir).map_err(|err| {
                RpcError::Failed(format!("Could not create .mast directory: {err}"))
            })?;
            if !std::fs::symlink_metadata(&dir).is_ok_and(|meta| meta.is_dir()) {
                return Err(RpcError::Failed(
                    "`.mast` is not a regular directory".into(),
                ));
            }
        }
        for item in pending {
            if !item.skip {
                write_atomic(&dir, item.filename, item.write.text.as_bytes())?;
            }
        }
    }
    read_space_files(&params.space_id, space_root)
}

#[inline(never)]
pub(super) fn handle(
    method: &str,
    params: serde_json::Value,
    resolve_space: impl FnOnce(&str) -> Result<PathBuf, RpcError>,
) -> Result<RpcReply, RpcError> {
    let files = match method {
        methods::GET_SPACE_CONTEXT_PROFILE => {
            let p: GetSpaceContextProfileParams = parse_params(params)?;
            let root = resolve_space(&p.space_id)?;
            read_space_files(&p.space_id, &root)?
        }
        methods::SAVE_SPACE_CONTEXT_PROFILE => {
            let p: SaveSpaceContextProfileParams = parse_params(params)?;
            let root = resolve_space(&p.space_id)?;
            save_space_files(&root, &p)?
        }
        other => return Err(RpcError::UnknownMethod(other.to_owned())),
    };
    RpcReply::value(&files)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn both_methods_follow_target_device_id() {
        for method in [
            methods::GET_SPACE_CONTEXT_PROFILE,
            methods::SAVE_SPACE_CONTEXT_PROFILE,
        ] {
            assert!(super::super::forwardable(method), "{method}");
        }
    }

    #[test]
    fn read_missing_space_files_returns_empty_without_errors() {
        let dir = tempdir().unwrap();
        let files = read_space_files("s1", dir.path()).unwrap();
        assert_eq!(files.space_id, "s1");
        assert!(!files.agents_exists);
        assert!(!files.context_toml_exists);
        assert!(files.agents_hash.is_none());
        assert!(files.context_toml_hash.is_none());
        assert!(files.diagnostics.is_empty());
    }

    #[test]
    fn create_update_conflict_and_idempotent_retry() {
        let dir = tempdir().unwrap();
        let agents_v1 = "# Space\n<!-- mast: roles=worker priority=high -->\nRules.\n".to_owned();
        let toml_v1 = "[profile.default]\nbudget_tokens = 800\n".to_owned();

        // Create both files from scratch (expected_hash = None).
        let created = save_space_files(
            dir.path(),
            &SaveSpaceContextProfileParams {
                space_id: "s1".into(),
                agents_md: Some(ContextProfileFileWrite {
                    text: agents_v1.clone(),
                    expected_hash: None,
                }),
                context_toml: Some(ContextProfileFileWrite {
                    text: toml_v1.clone(),
                    expected_hash: None,
                }),
            },
        )
        .unwrap();
        assert!(created.agents_exists && created.context_toml_exists);
        assert_eq!(created.agents_md, agents_v1);
        assert_eq!(created.context_toml, toml_v1);
        assert!(created.agents_hash.is_some());
        assert!(created.context_toml_hash.is_some());

        // Retrying the identical create payload after it landed succeeds idempotently.
        let replayed = save_space_files(
            dir.path(),
            &SaveSpaceContextProfileParams {
                space_id: "s1".into(),
                agents_md: Some(ContextProfileFileWrite {
                    text: agents_v1.clone(),
                    expected_hash: None,
                }),
                context_toml: Some(ContextProfileFileWrite {
                    text: toml_v1.clone(),
                    expected_hash: None,
                }),
            },
        )
        .unwrap();
        assert_eq!(replayed.agents_hash, created.agents_hash);

        // Concurrent external edit causes a conflict and leaves neither file partially updated.
        std::fs::write(dir.path().join(".mast/AGENTS.md"), "# External edit\n").unwrap();
        let conflict = save_space_files(
            dir.path(),
            &SaveSpaceContextProfileParams {
                space_id: "s1".into(),
                agents_md: Some(ContextProfileFileWrite {
                    text: "# Stale save\n".into(),
                    expected_hash: created.agents_hash.clone(),
                }),
                context_toml: Some(ContextProfileFileWrite {
                    text: "[profile.default]\nbudget_tokens = 1200\n".into(),
                    expected_hash: created.context_toml_hash.clone(),
                }),
            },
        );
        assert!(conflict.is_err(), "stale hash must be rejected");
        assert_eq!(
            std::fs::read_to_string(dir.path().join(".mast/context.toml")).unwrap(),
            toml_v1,
            "context.toml must stay untouched when AGENTS.md conflicts"
        );

        // Reloading and saving with the current hash succeeds.
        let reloaded = read_space_files("s1", dir.path()).unwrap();
        let updated = save_space_files(
            dir.path(),
            &SaveSpaceContextProfileParams {
                space_id: "s1".into(),
                agents_md: Some(ContextProfileFileWrite {
                    text: "# Updated\n".into(),
                    expected_hash: reloaded.agents_hash,
                }),
                context_toml: None,
            },
        )
        .unwrap();
        assert_eq!(updated.agents_md, "# Updated\n");
    }

    #[test]
    fn oversize_and_symlink_writes_are_rejected() {
        let dir = tempdir().unwrap();
        let oversize = save_space_files(
            dir.path(),
            &SaveSpaceContextProfileParams {
                space_id: "s1".into(),
                agents_md: Some(ContextProfileFileWrite {
                    text: "x".repeat(MAX_FILE_BYTES + 1),
                    expected_hash: None,
                }),
                context_toml: None,
            },
        );
        assert!(matches!(oversize, Err(RpcError::BadParams(_))));

        #[cfg(unix)]
        {
            let target = tempdir().unwrap();
            std::os::unix::fs::symlink(target.path(), dir.path().join(".mast")).unwrap();
            let read = read_space_files("s1", dir.path()).unwrap();
            assert!(!read.diagnostics.is_empty());
            let saved = save_space_files(
                dir.path(),
                &SaveSpaceContextProfileParams {
                    space_id: "s1".into(),
                    agents_md: Some(ContextProfileFileWrite {
                        text: "# Hi\n".into(),
                        expected_hash: None,
                    }),
                    context_toml: None,
                },
            );
            assert!(saved.is_err());
        }
    }

    #[test]
    fn truncated_and_non_utf8_files_are_read_only() {
        let dir = tempdir().unwrap();
        let mast = dir.path().join(".mast");
        std::fs::create_dir(&mast).unwrap();
        let big = "a".repeat(MAX_FILE_BYTES + 10);
        std::fs::write(mast.join(AGENTS_FILE), &big).unwrap();
        let mut bad = b"# ok\n".to_vec();
        bad.extend_from_slice(&[0xff, 0xfe, b'\n']);
        std::fs::write(mast.join(PROFILE_FILE), &bad).unwrap();

        let read = read_space_files("s1", dir.path()).unwrap();
        assert!(read.agents_read_only);
        assert!(read.context_toml_read_only);
        let save = |agents: bool, text: &str, hash: Option<String>| {
            let write = ContextProfileFileWrite {
                text: text.to_owned(),
                expected_hash: hash,
            };
            save_space_files(
                dir.path(),
                &SaveSpaceContextProfileParams {
                    space_id: "s1".into(),
                    agents_md: agents.then(|| write.clone()),
                    context_toml: (!agents).then_some(write),
                },
            )
        };
        assert!(save(true, &read.agents_md, read.agents_hash.clone()).is_err());
        assert!(save(false, &read.context_toml, read.context_toml_hash.clone()).is_err());
        // Disk is untouched.
        assert_eq!(
            std::fs::read(mast.join(AGENTS_FILE)).unwrap(),
            big.as_bytes()
        );
        assert_eq!(std::fs::read(mast.join(PROFILE_FILE)).unwrap(), bad);

        // A normal file is writable.
        std::fs::write(mast.join(AGENTS_FILE), "# fine\n").unwrap();
        let read = read_space_files("s1", dir.path()).unwrap();
        assert!(!read.agents_read_only);
        assert!(save(true, "# new\n", read.agents_hash).is_ok());
    }
}
