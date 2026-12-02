//! Regression: an `install` that removes packages from an already-bootstrapped
//! `vendor/` must drop their `autoload.files` (and PSR-4 prefixes) from the
//! generated autoloader. Before the fix, the warm-vendor path only patched the
//! classmap, so `autoload_static.php` kept requiring files from deleted
//! packages and `vendor/autoload.php` fatalled on the first request.

use composr::install::{run, InstallOptions};
use serde_json::json;
use std::path::Path;

fn write(path: &Path, body: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, body).unwrap();
}

fn opts(root: &Path) -> InstallOptions {
    InstallOptions {
        root: root.to_path_buf(),
        dev: true,
        no_scripts: true,
        dry_run: false,
        concurrency: 1,
        cache_dir: Some(root.join(".dist-cache")),
        strict_plugins: false,
        no_composer: true,
        composer_bin: None,
        no_discover: true,
    }
}

fn lock_with(packages: serde_json::Value) -> String {
    serde_json::to_string_pretty(&json!({
        "packages": packages,
        "packages-dev": [],
    }))
    .unwrap()
}

#[test]
fn removed_package_files_and_psr4_leave_the_autoloader() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    // Keep the per-package classmap cache inside the sandbox.
    std::env::set_var("XDG_CACHE_HOME", root.join(".xdg-cache"));

    write(
        &root.join("composer.json"),
        r#"{"name": "acme/app", "autoload": {"psr-4": {"App\\": "src/"}}}"#,
    );
    write(&root.join("src/Thing.php"), "<?php namespace App; class Thing {}\n");

    // A local path package carrying both a files-autoload and a PSR-4 prefix.
    write(
        &root.join("pkgs/gone/composer.json"),
        r#"{"name": "acme/gone", "autoload": {"files": ["bootstrap.php"], "psr-4": {"Gone\\": "src/"}}}"#,
    );
    write(&root.join("pkgs/gone/bootstrap.php"), "<?php\n");
    write(&root.join("pkgs/gone/src/Thing.php"), "<?php namespace Gone; class Thing {}\n");

    let gone = json!({
        "name": "acme/gone",
        "version": "dev-main",
        "type": "library",
        "dist": {"type": "path", "url": "pkgs/gone", "reference": "abc123"},
        "autoload": {"files": ["bootstrap.php"], "psr-4": {"Gone\\": "src/"}},
        "transport-options": {"symlink": false, "relative": true},
    });

    // 1. Old branch: package installed, full bootstrap generated.
    write(&root.join("composer.lock"), &lock_with(json!([gone])));
    let report = run(opts(root)).unwrap();
    assert_eq!(report.installed, 1);
    let static_before =
        std::fs::read_to_string(root.join("vendor/composer/autoload_static.php")).unwrap();
    assert!(static_before.contains("acme/gone/bootstrap.php"), "{static_before}");

    // 2. New branch: package gone from the lock; vendor is already bootstrapped.
    write(&root.join("composer.lock"), &lock_with(json!([])));
    let report = run(opts(root)).unwrap();
    assert_eq!(report.removed, 1);
    assert!(!root.join("vendor/acme/gone").exists());

    for file in [
        "autoload_static.php",
        "autoload_files.php",
        "autoload_psr4.php",
        "autoload_classmap.php",
    ] {
        let body = std::fs::read_to_string(root.join("vendor/composer").join(file)).unwrap();
        assert!(
            !body.contains("acme/gone"),
            "{file} still references the removed package:\n{body}"
        );
    }
    // The root's own autoload must survive the rewrite.
    let static_after =
        std::fs::read_to_string(root.join("vendor/composer/autoload_static.php")).unwrap();
    assert!(static_after.contains("App\\\\"), "{static_after}");
}

#[test]
fn root_autoload_change_without_package_ops_reaches_the_autoloader() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::env::set_var("XDG_CACHE_HOME", root.join(".xdg-cache"));

    write(
        &root.join("composer.json"),
        r#"{"name": "acme/app", "autoload": {"psr-4": {"App\\": "src/"}, "files": ["helpers/old.php"]}}"#,
    );
    write(&root.join("src/Thing.php"), "<?php namespace App; class Thing {}\n");
    write(&root.join("helpers/old.php"), "<?php\n");
    write(&root.join("composer.lock"), &lock_with(json!([])));
    run(opts(root)).unwrap();
    let before =
        std::fs::read_to_string(root.join("vendor/composer/autoload_static.php")).unwrap();
    assert!(before.contains("helpers/old.php"), "{before}");

    // Branch switch that only touches the root's autoload section: the old
    // helper is gone, a new one and a new PSR-4 prefix appear. Lock unchanged.
    std::fs::remove_file(root.join("helpers/old.php")).unwrap();
    write(&root.join("helpers/new.php"), "<?php\n");
    write(&root.join("lib/Other.php"), "<?php namespace Lib; class Other {}\n");
    write(
        &root.join("composer.json"),
        r#"{"name": "acme/app", "autoload": {"psr-4": {"App\\": "src/", "Lib\\": "lib/"}, "files": ["helpers/new.php"]}}"#,
    );
    let report = run(opts(root)).unwrap();
    assert_eq!((report.installed, report.removed), (0, 0));

    let static_php =
        std::fs::read_to_string(root.join("vendor/composer/autoload_static.php")).unwrap();
    assert!(!static_php.contains("helpers/old.php"), "{static_php}");
    assert!(static_php.contains("helpers/new.php"), "{static_php}");
    assert!(static_php.contains("Lib\\\\"), "{static_php}");
    let files_php =
        std::fs::read_to_string(root.join("vendor/composer/autoload_files.php")).unwrap();
    assert!(!files_php.contains("helpers/old.php"), "{files_php}");
    assert!(files_php.contains("helpers/new.php"), "{files_php}");
}

#[test]
fn unchanged_autoload_keeps_the_fast_path() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::env::set_var("XDG_CACHE_HOME", root.join(".xdg-cache"));

    write(
        &root.join("composer.json"),
        r#"{"name": "acme/app", "autoload": {"psr-4": {"App\\": "src/"}}}"#,
    );
    write(&root.join("src/Thing.php"), "<?php namespace App; class Thing {}\n");
    write(&root.join("composer.lock"), &lock_with(json!([])));
    run(opts(root)).unwrap();

    // Hand-edit autoload_real.php: only a full regeneration would undo it.
    let real = root.join("vendor/composer/autoload_real.php");
    let marked = format!("{}\n// marker\n", std::fs::read_to_string(&real).unwrap());
    std::fs::write(&real, &marked).unwrap();

    run(opts(root)).unwrap();
    assert_eq!(std::fs::read_to_string(&real).unwrap(), marked);
}
