//! `dump-autoload` must produce the same autoloader `install` would for the
//! same vendor/: it regenerates the bootstrap when the PSR-4 / PSR-0 /
//! `files` config changed, generates one when it's missing, splices the
//! natively replicated tbachert/spi class into the classmap, and otherwise
//! keeps the classmap-only fast path.

use composr::dump::{dump, DumpOptions};
use composr::install::{run, InstallOptions};
use serde_json::json;
use std::path::Path;

fn write(path: &Path, body: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, body).unwrap();
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn install(root: &Path) {
    run(InstallOptions {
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
    })
    .unwrap();
}

fn dump_autoload(root: &Path) {
    dump(DumpOptions {
        root: root.to_path_buf(),
        cache_path: None,
        with_dev: true,
        no_cache: false,
        dry_run: false,
        output_dir: None,
    })
    .unwrap();
}

fn project(root: &Path, autoload: serde_json::Value) {
    std::env::set_var("XDG_CACHE_HOME", root.join(".xdg-cache"));
    write(
        &root.join("composer.json"),
        &json!({"name": "acme/app", "autoload": autoload}).to_string(),
    );
    write(&root.join("src/Thing.php"), "<?php namespace App; class Thing {}\n");
    write(
        &root.join("composer.lock"),
        &json!({"packages": [], "packages-dev": []}).to_string(),
    );
}

#[test]
fn root_autoload_change_is_picked_up() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    project(root, json!({"psr-4": {"App\\": "src/"}, "files": ["helpers/old.php"]}));
    write(&root.join("helpers/old.php"), "<?php\n");
    install(root);

    std::fs::remove_file(root.join("helpers/old.php")).unwrap();
    write(&root.join("helpers/new.php"), "<?php\n");
    write(&root.join("lib/Other.php"), "<?php namespace Lib; class Other {}\n");
    write(
        &root.join("composer.json"),
        &json!({"name": "acme/app", "autoload": {
            "psr-4": {"App\\": "src/", "Lib\\": "lib/"},
            "files": ["helpers/new.php"],
        }})
        .to_string(),
    );
    dump_autoload(root);

    for file in ["autoload_static.php", "autoload_files.php"] {
        let body = read(&root.join("vendor/composer").join(file));
        assert!(!body.contains("helpers/old.php"), "{file}:\n{body}");
        assert!(body.contains("helpers/new.php"), "{file}:\n{body}");
    }
    assert!(read(&root.join("vendor/composer/autoload_psr4.php")).contains("Lib\\\\"));
}

#[test]
fn missing_bootstrap_is_generated() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    project(root, json!({"psr-4": {"App\\": "src/"}}));
    std::fs::create_dir_all(root.join("vendor")).unwrap();

    dump_autoload(root);

    assert!(read(&root.join("vendor/autoload.php")).contains("ComposerAutoloaderInit"));
    let static_php = read(&root.join("vendor/composer/autoload_static.php"));
    assert!(static_php.contains("App\\\\Thing"), "{static_php}");
    assert!(static_php.contains("Composer\\\\InstalledVersions"), "{static_php}");
}

#[test]
fn unchanged_config_keeps_the_fast_path() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    project(root, json!({"psr-4": {"App\\": "src/"}}));
    install(root);

    let real = root.join("vendor/composer/autoload_real.php");
    let marked = format!("{}\n// marker\n", read(&real));
    std::fs::write(&real, &marked).unwrap();
    write(&root.join("src/Added.php"), "<?php namespace App; class Added {}\n");

    dump_autoload(root);

    assert_eq!(read(&real), marked, "fast path must not rewrite autoload_real.php");
    assert!(read(&root.join("vendor/composer/autoload_classmap.php")).contains("App\\\\Added"));
}

#[test]
fn spi_generated_class_survives_dump_autoload() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::env::set_var("XDG_CACHE_HOME", root.join(".xdg-cache"));
    write(
        &root.join("composer.json"),
        &json!({
            "name": "acme/app",
            "autoload": {"psr-4": {"App\\": "src/"}},
            "config": {"allow-plugins": {"tbachert/spi": true}},
        })
        .to_string(),
    );
    write(&root.join("src/Thing.php"), "<?php namespace App; class Thing {}\n");
    write(&root.join("pkgs/spi/composer.json"), r#"{"name": "tbachert/spi"}"#);
    let spi = json!({
        "name": "tbachert/spi",
        "version": "dev-main",
        "type": "composer-plugin",
        "dist": {"type": "path", "url": "pkgs/spi", "reference": "abc"},
        "transport-options": {"symlink": false, "relative": true},
    });
    write(
        &root.join("composer.lock"),
        &json!({"packages": [spi], "packages-dev": []}).to_string(),
    );
    install(root);
    let generated = "Nevay\\\\SPI\\\\GeneratedServiceProviderData";
    assert!(read(&root.join("vendor/composer/autoload_classmap.php")).contains(generated));

    dump_autoload(root);

    for file in ["autoload_classmap.php", "autoload_static.php"] {
        let body = read(&root.join("vendor/composer").join(file));
        assert!(body.contains(generated), "{file} lost the SPI class:\n{body}");
    }
}

#[test]
fn regeneration_keeps_an_existing_platform_check() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    project(root, json!({"psr-4": {"App\\": "src/"}}));
    install(root);

    // As if composer had written the bootstrap: real checks, no fingerprint.
    let check = root.join("vendor/composer/platform_check.php");
    std::fs::write(&check, "<?php // composer's real checks\n").unwrap();
    std::fs::remove_file(root.join("vendor/composer/.composr-autoload-fingerprint")).unwrap();

    dump_autoload(root);

    assert!(root.join("vendor/composer/.composr-autoload-fingerprint").exists());
    assert_eq!(read(&check), "<?php // composer's real checks\n");
}
