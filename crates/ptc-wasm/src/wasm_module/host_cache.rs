//! Host-private Wasmtime disk compilation cache (`<data_dir>/cache/wasm-host-v1`).
//!
//! Strictly opt-in via [`init_host_wasm_cache`]: unit tests that never initialize
//! a cache directory run cache-less and deterministically.
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::Duration;

use wasmtime::{Cache, CacheConfig, Config, Engine};

const SOFT_SIZE_LIMIT_BYTES: u64 = 256 * 1024 * 1024;
const SOFT_FILE_COUNT_LIMIT: u64 = 128;
const EPOCH_TICK_MS: u64 = 10;

static HOST_CACHE_DIR: OnceLock<PathBuf> = OnceLock::new();

struct WasmEpochControl {
    active_stores: Mutex<usize>,
    wake: Condvar,
}

fn wasm_epoch_control() -> &'static WasmEpochControl {
    static CTRL: OnceLock<WasmEpochControl> = OnceLock::new();
    CTRL.get_or_init(|| WasmEpochControl {
        active_stores: Mutex::new(0),
        wake: Condvar::new(),
    })
}

/// Active-store guard that wakes both the `wasm_module_engine` epoch ticker
/// (in-process guests) and `ptc`'s epoch ticker (process workers).
pub(crate) struct WasmEpochGuard {
    _ptc: crate::ptc::ActiveEpochGuard,
}

impl WasmEpochGuard {
    pub(crate) fn acquire() -> Self {
        let ptc = crate::ptc::ActiveEpochGuard::acquire();
        let ctrl = wasm_epoch_control();
        if let Ok(mut count) = ctrl.active_stores.lock() {
            *count += 1;
            if *count == 1 {
                ctrl.wake.notify_all();
            }
        }
        Self { _ptc: ptc }
    }
}

impl Drop for WasmEpochGuard {
    fn drop(&mut self) {
        let ctrl = wasm_epoch_control();
        if let Ok(mut count) = ctrl.active_stores.lock() {
            *count = count.saturating_sub(1);
        }
    }
}

/// Shared Wasmtime engine for compiled `wasm_module` plugins, wired with the
/// optional Host-private disk cache and async fiber stack sizing.
pub(crate) fn wasm_module_engine() -> Result<&'static Engine, String> {
    static ENGINE: OnceLock<Result<Engine, String>> = OnceLock::new();
    let entry = ENGINE.get_or_init(|| {
        let mut config = crate::ptc::base_config();
        configure_engine_cache(&mut config);
        if cfg!(debug_assertions) {
            config.cranelift_opt_level(wasmtime::OptLevel::None);
            config.async_stack_size(4 * 1024 * 1024);
        } else {
            config.async_stack_size(2 * 1024 * 1024);
        }
        config.consume_fuel(true);
        config.epoch_interruption(true);
        let engine = Engine::new(&config).map_err(|e| format!("wasmtime module engine: {e:#}"))?;
        let ticker_engine = engine.clone();
        std::thread::Builder::new()
            .name("agistack-wasm-epoch".into())
            .spawn(move || {
                let ctrl = wasm_epoch_control();
                loop {
                    {
                        let mut guard = match ctrl.active_stores.lock() {
                            Ok(g) => g,
                            Err(poisoned) => poisoned.into_inner(),
                        };
                        while *guard == 0 {
                            guard = match ctrl.wake.wait(guard) {
                                Ok(g) => g,
                                Err(poisoned) => poisoned.into_inner(),
                            };
                        }
                    }
                    std::thread::sleep(Duration::from_millis(EPOCH_TICK_MS));
                    ticker_engine.increment_epoch();
                }
            })
            .map_err(|e| format!("wasm module epoch ticker spawn: {e}"))?;
        Ok(engine)
    });
    entry.as_ref().map_err(Clone::clone)
}

/// Validate and register the Host-private Wasmtime disk cache directory.
///
/// Must be called early during `agistack-host` startup before any Wasmtime
/// `Engine` is constructed. Enforces non-symlink `0o700` leaf permissions on
/// Unix while tolerating Kubernetes `emptyDir` mount roots (`0o2775` owned by
/// the current UID/GID). Never mutates process-wide `umask`.
pub fn init_host_wasm_cache(dir: &Path) -> Result<(), String> {
    let validated = prepare_cache_dir(dir)?;
    // Smoke-test Wasmtime cache initialization before locking in the path.
    let _ = build_wasmtime_cache(&validated)?;
    if let Some(existing) = HOST_CACHE_DIR.get() {
        if existing == &validated {
            return Ok(());
        }
        return Err(format!(
            "host wasm cache already initialized at {}",
            existing.display()
        ));
    }
    let _ = HOST_CACHE_DIR.set(validated);
    Ok(())
}

pub(crate) fn configure_engine_cache(config: &mut Config) {
    if let Some(dir) = HOST_CACHE_DIR.get() {
        if let Ok(cache) = build_wasmtime_cache(dir) {
            config.cache(Some(cache));
        }
    }
}

pub(crate) fn build_wasmtime_cache(dir: &Path) -> Result<Cache, String> {
    let mut cfg = CacheConfig::new();
    cfg.with_directory(dir)
        .with_files_total_size_soft_limit(SOFT_SIZE_LIMIT_BYTES)
        .with_file_count_soft_limit(SOFT_FILE_COUNT_LIMIT);
    Cache::new(cfg).map_err(|e| format!("wasmtime disk cache init: {e:#}"))
}

fn absolutize(path: &Path) -> Result<PathBuf, String> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .map_err(|e| format!("resolve current dir for wasm cache: {e}"))
    }
}

fn prepare_cache_dir(dir: &Path) -> Result<PathBuf, String> {
    let abs = absolutize(dir)?;

    #[cfg(unix)]
    {
        prepare_cache_dir_unix(&abs)?;
    }

    #[cfg(not(unix))]
    {
        if let Ok(meta) = fs::symlink_metadata(&abs) {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(format!(
                    "wasm cache path must be a real directory: {}",
                    abs.display()
                ));
            }
        }
        fs::create_dir_all(&abs).map_err(|e| format!("create wasm cache dir: {e}"))?;
    }

    Ok(abs)
}

#[cfg(unix)]
fn prepare_cache_dir_unix(abs: &Path) -> Result<(), String> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};

    let euid = rustix::process::geteuid().as_raw();
    let egid = rustix::process::getegid().as_raw();

    // Reject symlinks on the target leaf or its immediate parent directory.
    if let Ok(meta) = fs::symlink_metadata(abs) {
        if meta.file_type().is_symlink() {
            return Err(format!("wasm cache path is a symlink: {}", abs.display()));
        }
        if !meta.is_dir() {
            return Err(format!(
                "wasm cache path is not a directory: {}",
                abs.display()
            ));
        }
        let mode = meta.mode() & 0o7777;
        if meta.uid() != euid {
            return Err(format!(
                "wasm cache directory {} is owned by uid {}, expected {}",
                abs.display(),
                meta.uid(),
                euid
            ));
        }
        if (mode & 0o077) != 0 {
            return Err(format!(
                "wasm cache directory {} has insecure permissions {:04o}; expected 0700",
                abs.display(),
                mode
            ));
        }
    }

    if let Some(parent) = abs.parent() {
        validate_existing_ancestors_unix(parent, euid, egid)?;
        fs::create_dir_all(parent).map_err(|e| format!("create wasm cache parent dir: {e}"))?;
        // Re-check immediate parent is not a symlink after creation.
        let parent_meta = fs::symlink_metadata(parent)
            .map_err(|e| format!("stat wasm cache parent {}: {e}", parent.display()))?;
        if parent_meta.file_type().is_symlink() || !parent_meta.is_dir() {
            return Err(format!(
                "wasm cache parent is not a real directory: {}",
                parent.display()
            ));
        }
    }

    if !abs.exists() {
        let mut builder = fs::DirBuilder::new();
        builder.mode(0o700);
        builder
            .create(abs)
            .map_err(|e| format!("create wasm cache dir {}: {e}", abs.display()))?;
    }

    // Enforce exact 0o700 on the leaf without touching global umask.
    fs::set_permissions(abs, fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("chmod 0700 wasm cache dir {}: {e}", abs.display()))?;

    let final_meta = fs::symlink_metadata(abs)
        .map_err(|e| format!("verify wasm cache dir {}: {e}", abs.display()))?;
    if final_meta.file_type().is_symlink() || !final_meta.is_dir() {
        return Err(format!(
            "wasm cache path is not a real directory: {}",
            abs.display()
        ));
    }
    if final_meta.uid() != euid || (final_meta.mode() & 0o077) != 0 {
        return Err(format!(
            "wasm cache directory {} failed ownership/mode verification",
            abs.display()
        ));
    }
    Ok(())
}

#[cfg(unix)]
fn validate_existing_ancestors_unix(start: &Path, euid: u32, egid: u32) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;

    for (depth, ancestor) in start.ancestors().enumerate() {
        if ancestor == Path::new("/") {
            break;
        }
        let Ok(lmeta) = fs::symlink_metadata(ancestor) else {
            continue;
        };
        // Reject user-controlled symlinks near the cache root (immediate parent
        // and its parent); allow OS-owned system symlinks like macOS /var -> /private/var.
        if lmeta.file_type().is_symlink() {
            if depth <= 1 || lmeta.uid() == euid {
                return Err(format!(
                    "wasm cache ancestor is a symlink: {}",
                    ancestor.display()
                ));
            }
            continue;
        }
        let mode = lmeta.mode() & 0o7777;
        let uid = lmeta.uid();
        let gid = lmeta.gid();
        // Standard sticky temp directories (e.g. /tmp with 0o1777 owned by root) are safe.
        if uid == 0 && (mode & 0o1000) != 0 {
            continue;
        }
        if (mode & 0o002) != 0 {
            return Err(format!(
                "wasm cache ancestor {} is world-writable ({:04o})",
                ancestor.display(),
                mode
            ));
        }
        if uid != euid && uid != 0 {
            return Err(format!(
                "wasm cache ancestor {} is owned by untrusted uid {}",
                ancestor.display(),
                uid
            ));
        }
        // Allow K8s emptyDir + fsGroup (0o2775 where uid == euid && gid == egid),
        // reject group-writable dirs owned by a foreign group (unless root-owned).
        if (mode & 0o020) != 0 && uid != 0 && !(uid == euid && gid == egid) {
            return Err(format!(
                "wasm cache ancestor {} is group-writable by foreign group (uid={}, gid={}, mode={:04o})",
                ancestor.display(),
                uid,
                gid,
                mode
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use wasmtime::{Engine, Module};

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_and_world_writable_dirs_and_accepts_k8s_fsgroup_parent() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let tmp = tempfile::tempdir().unwrap();
        let real_target = tmp.path().join("real");
        fs::create_dir_all(&real_target).unwrap();
        let link = tmp.path().join("link-cache");
        symlink(&real_target, &link).unwrap();
        let err = prepare_cache_dir(&link).unwrap_err();
        assert!(err.contains("symlink"), "unexpected error: {err}");

        // Existing world-writable leaf dir must be rejected fail-closed.
        let wide_leaf = tmp.path().join("wide-leaf");
        fs::create_dir_all(&wide_leaf).unwrap();
        fs::set_permissions(&wide_leaf, fs::Permissions::from_mode(0o777)).unwrap();
        let err = prepare_cache_dir(&wide_leaf).unwrap_err();
        assert!(
            err.contains("insecure permissions"),
            "unexpected error: {err}"
        );

        // Non-sticky world-writable parent must be rejected.
        let wide_parent = tmp.path().join("wide-parent");
        fs::create_dir_all(&wide_parent).unwrap();
        fs::set_permissions(&wide_parent, fs::Permissions::from_mode(0o777)).unwrap();
        let err = prepare_cache_dir(&wide_parent.join("wasm-host-v1")).unwrap_err();
        assert!(err.contains("world-writable"), "unexpected error: {err}");

        // Kubernetes emptyDir with fsGroup (0o2775, same uid & gid) must succeed
        // and create a strict 0o700 leaf.
        let k8s_parent = tmp.path().join("k8s-emptydir");
        fs::create_dir_all(&k8s_parent).unwrap();
        fs::set_permissions(&k8s_parent, fs::Permissions::from_mode(0o2775)).unwrap();
        let leaf = prepare_cache_dir(&k8s_parent.join("cache").join("wasm-host-v1")).unwrap();
        let meta = fs::symlink_metadata(&leaf).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o700);
    }

    #[test]
    fn disk_cache_persists_compiled_module_across_fresh_engines() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = prepare_cache_dir(&tmp.path().join("cache").join("wasm-host-v1")).unwrap();
        let wasm = wat::parse_str(
            r#"(module (func (export "add") (param i32 i32) (result i32) local.get 0 local.get 1 i32.add))"#,
        )
        .unwrap();

        let make_engine = || {
            let mut cfg = crate::ptc::base_config();
            cfg.cache(Some(build_wasmtime_cache(&dir).unwrap()));
            Engine::new(&cfg).unwrap()
        };

        let engine_a = make_engine();
        let _mod_a = Module::new(&engine_a, &wasm).unwrap();

        // Confirm Wasmtime wrote at least one cached artifact into the private cache dir.
        let has_files = walk_has_files(&dir);
        assert!(
            has_files,
            "expected Wasmtime disk cache files in {}",
            dir.display()
        );

        // A brand-new Engine pointed at the same cache directory loads cleanly.
        let engine_b = make_engine();
        let mod_b = Module::new(&engine_b, &wasm).unwrap();
        assert!(mod_b.get_export("add").is_some());
    }

    fn walk_has_files(root: &Path) -> bool {
        let Ok(entries) = fs::read_dir(root) else {
            return false;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file() {
                return true;
            }
            if path.is_dir() && walk_has_files(&path) {
                return true;
            }
        }
        false
    }
}
