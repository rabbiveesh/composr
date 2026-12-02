//! `dump-autoload` core — same logic that used to live inline in main.rs,
//! lifted into a library function so `install` can call it after extracting
//! packages.

use crate::bootstrap::{autoload_fingerprint, fingerprint_matches, write_bootstrap, BootstrapInput};
use crate::cache::{hash_composer_lock, Cache, CacheEntry};
use crate::composer_shim::bootstrap_complete;
use crate::classmap_cache::{ClassmapCache, PackageClassmap};
use crate::config::{PackageAutoload, ResolvedConfig};
use crate::emit::{
    render_classmap_php, render_static_classmap_body, replace_static_classmap, ClassMap,
};
use crate::filter::admit;
use crate::lock::Lock;
use crate::parse::{Declaration, PhpParser};
use crate::walk::{collect_files, PhpFile};
use anyhow::{Context, Result};
use rayon::prelude::*;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Instant;

#[derive(Debug, Clone)]
pub struct DumpOptions {
    pub root: PathBuf,
    pub cache_path: Option<PathBuf>,
    pub with_dev: bool,
    pub no_cache: bool,
    pub dry_run: bool,
    pub output_dir: Option<PathBuf>,
}

#[derive(Debug, Default, Clone)]
pub struct DumpStats {
    pub walked: usize,
    pub hits: usize,
    pub misses: usize,
    pub errors: usize,
    pub classes: usize,
    pub elapsed_ms: u128,
    /// Number of vendor packages whose contribution was loaded from the
    /// per-package classmap cache (no walk, no parse).
    pub package_cache_hits: usize,
    /// Number of vendor packages we walked and parsed because their
    /// per-package cache file was absent (and then wrote afterward).
    pub package_cache_misses: usize,
    /// How the autoloader was written; `None` when nothing was written
    /// (dry run, or callers that only build the classmap).
    pub mode: Option<AutoloadMode>,
}

/// Compute the classmap without writing anything. Returned alongside the
/// ResolvedConfig + DumpStats so callers (the bootstrap path in install.rs,
/// in particular) can write a different shape of output without redoing the
/// expensive walk + parse work.
///
/// Two layers of caching:
///
/// 1. **Per-package classmap cache** (`classmap_cache.rs`) — keyed by
///    `(package_name, dist.reference)`, stored under
///    `$XDG_CACHE_HOME/composr/classmap/`. Survives `rm -rf vendor`. On
///    a hit we skip walk + parse + admission for that package and merge
///    the cached entries straight into the map.
/// 2. **Per-file mtime cache** (`cache.rs`) — keyed by file path with
///    `(mtime_ns, size)` fingerprint. Used for everything we still have
///    to walk: the project root, path-installs, and packages whose
///    per-package cache was missing. Lives inside `vendor/composer/`.
pub fn build_classmap(opts: &DumpOptions) -> Result<(ResolvedConfig, ClassMap, DumpStats)> {
    let started = Instant::now();
    let root = opts.root.clone();
    let cache_path = opts.cache_path.clone().unwrap_or_else(|| {
        root.join("vendor")
            .join("composer")
            .join(".classmap-cache.bin")
    });

    tracing::info!(?root, "loading composer config");
    let cfg = ResolvedConfig::load(&root, opts.with_dev)?;
    tracing::info!(packages = cfg.packages.len(), "config loaded");

    let map = Mutex::new(ClassMap::new());

    // Tier 1: per-package shared cache. Try to satisfy as many packages
    // as possible from `~/.cache/composr/classmap/`. Each hit means we
    // skip the walk + parse for that package entirely.
    let pkg_cache = if opts.no_cache {
        None
    } else {
        ClassmapCache::discover(None)
    };
    let pkg_hits = AtomicUsize::new(0);
    let pkg_misses = AtomicUsize::new(0);

    // Partition packages: cache-hit (just merge), cache-miss-or-uncacheable
    // (walk + parse). The root is always uncacheable; vendor packages
    // need both a cache and a reference to be cacheable.
    let mut to_walk: Vec<&PackageAutoload> = Vec::with_capacity(cfg.packages.len());
    // Track which packages we walked + need to write back to the cache.
    // Stored as &PackageAutoload so we can fetch their reference at save time.
    let mut walked_packages_to_cache: Vec<&PackageAutoload> = Vec::new();

    for pkg in &cfg.packages {
        let cacheable = pkg_cache.is_some() && pkg.reference.is_some();
        if cacheable {
            let cache = pkg_cache.as_ref().unwrap();
            let reference = pkg.reference.as_deref().unwrap();
            if let Some(entry) = cache.load(&pkg.name, reference) {
                merge_cached_into_map(&entry, &pkg.root, &map);
                pkg_hits.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            // Cache file absent or unreadable — walk this package and
            // remember to cache the result afterward.
            pkg_misses.fetch_add(1, Ordering::Relaxed);
            walked_packages_to_cache.push(pkg);
        }
        to_walk.push(pkg);
    }

    // Tier 2: per-file mtime cache (existing behavior) for the
    // packages we still have to walk.
    let walked: Vec<PhpFile> = to_walk
        .par_iter()
        .map(|pkg| collect_files(pkg).unwrap_or_default())
        .reduce(Vec::new, |mut a, b| {
            a.extend(b);
            a
        });
    tracing::info!(
        files = walked.len(),
        pkg_hits = pkg_hits.load(Ordering::Relaxed),
        pkg_misses = pkg_misses.load(Ordering::Relaxed),
        "walk complete"
    );

    let lock_hash = hash_composer_lock(&root);
    let mut cache = if opts.no_cache {
        Cache::empty(lock_hash)
    } else {
        Cache::load_or_empty(&cache_path, lock_hash)
    };

    let hits = AtomicUsize::new(0);
    let misses = AtomicUsize::new(0);
    let errors = AtomicUsize::new(0);
    let new_entries: Mutex<Vec<(PathBuf, CacheEntry)>> = Mutex::new(Vec::new());

    let snapshot = std::mem::take(&mut cache.entries);

    // Per-package admission collector — for each package we walk, we
    // also collect its post-admission entries so we can persist them
    // to the per-package cache afterward. Keyed by &str of the package
    // root path; we'll resolve back to PackageAutoload at save time.
    let pkg_root_to_name: std::collections::HashMap<PathBuf, &str> = walked_packages_to_cache
        .iter()
        .map(|p| (p.root.clone(), p.name.as_str()))
        .collect();
    let per_pkg_entries: Mutex<
        std::collections::HashMap<String, Vec<(Vec<u8>, String)>>,
    > = Mutex::new(std::collections::HashMap::new());

    walked.par_iter().for_each_init(PhpParser::new, |parser, pf| {
        let decls_owned: Vec<Declaration>;
        let decls: &Vec<Declaration> = match snapshot.get(&pf.path) {
            Some(entry) if entry.mtime_ns == pf.mtime_ns && entry.size == pf.size => {
                hits.fetch_add(1, Ordering::Relaxed);
                &entry.declarations
            }
            _ => {
                misses.fetch_add(1, Ordering::Relaxed);
                let bytes = match std::fs::read(&pf.path) {
                    Ok(b) => b,
                    Err(e) => {
                        errors.fetch_add(1, Ordering::Relaxed);
                        tracing::warn!("read failed {}: {e}", pf.path.display());
                        return;
                    }
                };
                decls_owned = parser.extract(&bytes);
                let entry = CacheEntry {
                    mtime_ns: pf.mtime_ns,
                    size: pf.size,
                    declarations: decls_owned.clone(),
                };
                new_entries.lock().unwrap().push((pf.path.clone(), entry));
                &decls_owned
            }
        };
        if decls.is_empty() {
            return;
        }

        // Determine whether this file belongs to a package whose
        // per-package cache we'll be writing.
        let owning_pkg_name: Option<(&str, &Path)> =
            pkg_root_to_name.iter().find_map(|(pkg_root, name)| {
                if pf.path.starts_with(pkg_root) {
                    Some((*name, pkg_root.as_path()))
                } else {
                    None
                }
            });

        let mut m = map.lock().unwrap();
        let mut staged_for_pkg_cache: Vec<(Vec<u8>, String)> = Vec::new();
        for d in decls {
            if !admit(d, &pf.path, &pf.source) {
                continue;
            }
            let inserted = match m.entry(d.fqcn.clone()) {
                std::collections::btree_map::Entry::Vacant(v) => {
                    v.insert(pf.path.clone());
                    true
                }
                std::collections::btree_map::Entry::Occupied(_) => false,
            };
            // We cache this admission outcome for the package even if
            // another package already claimed the FQCN — the cache
            // captures "what this package contributes," and the global
            // first-wins merge happens at hit time too.
            if let Some((_, pkg_root)) = owning_pkg_name {
                if let Ok(rel) = pf.path.strip_prefix(pkg_root) {
                    if let Some(rel_str) = rel.to_str() {
                        let _ = inserted;
                        staged_for_pkg_cache.push((d.fqcn.clone(), rel_str.to_string()));
                    }
                }
            }
        }
        drop(m);

        if let Some((name, _)) = owning_pkg_name {
            if !staged_for_pkg_cache.is_empty() {
                let mut by_pkg = per_pkg_entries.lock().unwrap();
                by_pkg
                    .entry(name.to_string())
                    .or_default()
                    .extend(staged_for_pkg_cache);
            }
        }
    });

    let installed = cfg.vendor_dir.join("composer").join("InstalledVersions.php");
    if installed.is_file() {
        let mut m = map.lock().unwrap();
        m.entry(b"Composer\\InstalledVersions".to_vec())
            .or_insert(installed);
    }

    let walked_paths: std::collections::HashSet<_> =
        walked.iter().map(|f| f.path.clone()).collect();
    let mut entries = std::collections::HashMap::new();
    for (p, e) in snapshot {
        if walked_paths.contains(&p) {
            entries.insert(p, e);
        }
    }
    for (p, e) in new_entries.into_inner().unwrap() {
        entries.insert(p, e);
    }
    cache.entries = entries;

    let map = map.into_inner().unwrap();

    if !opts.no_cache {
        cache.save(&cache_path).ok();
    }

    // Persist per-package caches for the misses we just walked. Errors
    // are best-effort — log and continue, never fail the install.
    if let Some(pkg_cache_ref) = pkg_cache.as_ref() {
        let by_pkg = per_pkg_entries.into_inner().unwrap();
        for pkg in &walked_packages_to_cache {
            let reference = match pkg.reference.as_deref() {
                Some(r) => r,
                None => continue,
            };
            let entries = by_pkg.get(&pkg.name).cloned().unwrap_or_default();
            let payload = PackageClassmap {
                version: 1,
                entries,
            };
            if let Err(e) = pkg_cache_ref.save(&pkg.name, reference, &payload) {
                tracing::warn!(
                    "could not save classmap cache for {}: {e}",
                    pkg.name
                );
            }
        }
    }

    let stats = DumpStats {
        walked: walked.len(),
        hits: hits.load(Ordering::Relaxed),
        misses: misses.load(Ordering::Relaxed),
        errors: errors.load(Ordering::Relaxed),
        classes: map.len(),
        elapsed_ms: started.elapsed().as_millis(),
        package_cache_hits: pkg_hits.load(Ordering::Relaxed),
        package_cache_misses: pkg_misses.load(Ordering::Relaxed),
        mode: None,
    };
    Ok((cfg, map, stats))
}

/// Merge a per-package cache hit into the global classmap. First-wins
/// semantics for FQCN collisions, mirroring how the walked path
/// inserts via `or_insert`.
fn merge_cached_into_map(
    cached: &PackageClassmap,
    pkg_root: &Path,
    map: &Mutex<ClassMap>,
) {
    if cached.entries.is_empty() {
        return;
    }
    let mut m = map.lock().unwrap();
    for (fqcn, relpath) in &cached.entries {
        let abs = pkg_root.join(relpath);
        m.entry(fqcn.clone()).or_insert(abs);
    }
}

/// Standalone dump-autoload. Writes the same autoloader `install` would for
/// the current vendor/ — see [`write_autoload`].
pub fn dump(opts: DumpOptions) -> Result<DumpStats> {
    let (cfg, mut map, mut stats) = build_classmap(&opts)?;

    if !opts.dry_run {
        let root_composer = cfg.root.join("composer.json");
        let root_json: Value = serde_json::from_slice(
            &std::fs::read(&root_composer)
                .with_context(|| format!("reading {}", root_composer.display()))?,
        )
        .with_context(|| format!("parsing {}", root_composer.display()))?;
        let lock_path = cfg.root.join("composer.lock");
        let lock = if lock_path.is_file() {
            Some(Lock::read(&lock_path)?)
        } else {
            None
        };
        let mode = write_autoload(
            &cfg,
            &mut map,
            &AutoloadContext {
                root_json: &root_json,
                lock: lock.as_ref(),
                with_dev: opts.with_dev,
                output_dir: opts.output_dir.as_deref(),
            },
        )?;
        stats.classes = map.len();
        stats.mode = Some(mode);
    }

    Ok(stats)
}

/// How [`write_autoload`] wrote the autoloader.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoloadMode {
    /// Every autoload file regenerated from the resolved config.
    Bootstrap,
    /// Only the classmap rewritten; everything else already matched.
    Incremental,
}

impl AutoloadMode {
    pub fn as_str(self) -> &'static str {
        match self {
            AutoloadMode::Bootstrap => "bootstrap",
            AutoloadMode::Incremental => "incremental",
        }
    }
}

/// What [`write_autoload`] needs beyond the resolved config and classmap.
pub struct AutoloadContext<'a> {
    pub root_json: &'a Value,
    /// `None` when the project has no composer.lock (dump-autoload only).
    pub lock: Option<&'a Lock>,
    pub with_dev: bool,
    /// Write into this directory instead of `vendor/composer/` (and put
    /// `autoload.php` there instead of `vendor/`). Paths inside the files
    /// still point at the real vendor/.
    pub output_dir: Option<&'a Path>,
}

/// Write the autoloader for `cfg` + `classmap`. Shared by `install` and
/// `dump-autoload` so both always produce the same files.
///
/// 1. Native tbachert/spi replication (its pre-autoload-dump hook): writes
///    `GeneratedServiceProviderData.php` and adds its class to `classmap`.
/// 2. Full regeneration when the bootstrap is missing or the merged PSR-4 /
///    PSR-0 / `files` config differs from the one it was generated from
///    ([`autoload_fingerprint`]). That covers packages added or removed, a
///    branch switch editing the root's `autoload`, and a path package's
///    composer.json changing; patching only the classmap there would leave
///    `require`s of deleted files in autoload_static.php.
/// 3. Otherwise the fast path: rewrite autoload_classmap.php and patch the
///    classmap block of autoload_static.php.
pub fn write_autoload(
    cfg: &ResolvedConfig,
    classmap: &mut ClassMap,
    ctx: &AutoloadContext,
) -> Result<AutoloadMode> {
    let real_composer_dir = cfg.vendor_dir.join("composer");
    let composer_dir = ctx.output_dir.unwrap_or(&real_composer_dir);
    std::fs::create_dir_all(composer_dir)
        .with_context(|| format!("creating {}", composer_dir.display()))?;

    if let Some(lock) = ctx.lock {
        splice_spi(lock, ctx, &cfg.vendor_dir, composer_dir, classmap)?;
    }

    let bootstrap_missing = !bootstrap_complete(&cfg.vendor_dir);
    let fingerprint = autoload_fingerprint(&cfg.root, &cfg.vendor_dir, &cfg.packages);
    if !bootstrap_missing && fingerprint_matches(&cfg.vendor_dir, &fingerprint) {
        write_outputs(&cfg.root, &cfg.vendor_dir, composer_dir, classmap)
            .context("writing autoload files (incremental)")?;
        return Ok(AutoloadMode::Incremental);
    }

    if bootstrap_missing {
        tracing::info!("autoload bootstrap missing — generating natively");
    } else {
        tracing::info!("autoload config changed — regenerating autoload bootstrap");
    }
    // write_bootstrap creates InstalledVersions.php; on a cold vendor/ it
    // didn't exist when the classmap was built, so register it here.
    classmap
        .entry(b"Composer\\InstalledVersions".to_vec())
        .or_insert_with(|| real_composer_dir.join("InstalledVersions.php"));
    let suffix = ctx
        .lock
        .and_then(|l| l.content_hash.clone())
        .unwrap_or_else(|| crate::install::md5_hex_export(b"composr-fallback"));
    write_bootstrap(&BootstrapInput {
        root: &cfg.root,
        vendor_dir: &cfg.vendor_dir,
        packages: &cfg.packages,
        classmap,
        suffix: &suffix,
        output_dir: ctx.output_dir,
    })
    .context("writing autoload bootstrap")?;
    Ok(AutoloadMode::Bootstrap)
}

/// pre-autoload-dump native replication for tbachert/spi.
fn splice_spi(
    lock: &Lock,
    ctx: &AutoloadContext,
    vendor_dir: &Path,
    composer_dir: &Path,
    classmap: &mut ClassMap,
) -> Result<()> {
    if !crate::spi::is_present(lock, ctx.with_dev) || !crate::spi::is_allowed(ctx.root_json) {
        return Ok(());
    }
    let unsupported = crate::spi::packages_with_autoload_files_spi(lock, ctx.with_dev);
    if !unsupported.is_empty() {
        tracing::warn!(
            "skipping native SPI replication: packages use `extra.spi-config.autoload-files` \
             (require PHP at install time): {}",
            unsupported.join(", ")
        );
        return Ok(());
    }
    let mappings = crate::spi::collect(lock, ctx.with_dev, ctx.root_json);
    let body = crate::spi::render(&mappings, lock, ctx.with_dev, classmap);
    let path = crate::spi::write(composer_dir, &body)
        .context("writing GeneratedServiceProviderData.php")?;
    let (key, value) = crate::spi::classmap_entry(vendor_dir);
    classmap.insert(key, value);
    tracing::info!("wrote {} ({} services)", path.display(), mappings.services.len());
    Ok(())
}

pub fn write_outputs(
    root: &Path,
    vendor_dir: &Path,
    output_dir: &Path,
    map: &ClassMap,
) -> Result<()> {
    std::fs::create_dir_all(output_dir).ok();

    let classmap_php = render_classmap_php(map, root, vendor_dir);
    write_atomic_bytes(&output_dir.join("autoload_classmap.php"), &classmap_php)?;

    let real_static = vendor_dir.join("composer").join("autoload_static.php");
    let out_static = output_dir.join("autoload_static.php");
    if real_static.exists() {
        let existing = std::fs::read(&real_static)
            .with_context(|| format!("reading {}", real_static.display()))?;
        let body = render_static_classmap_body(map, root, vendor_dir);
        let updated = replace_static_classmap(&existing, &body)?;
        write_atomic_bytes(&out_static, &updated)?;
    } else {
        tracing::warn!(
            "{} does not exist; skipping static autoload update — \
             run `composer dump-autoload --no-scripts` once to bootstrap it",
            real_static.display()
        );
    }
    Ok(())
}

fn write_atomic_bytes(path: &Path, contents: &[u8]) -> Result<()> {
    let tmp = path.with_extension("php.tmp");
    std::fs::write(&tmp, contents)
        .with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, path)
        .with_context(|| format!("renaming into {}", path.display()))?;
    Ok(())
}
