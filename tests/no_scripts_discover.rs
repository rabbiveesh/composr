//! `install --no-scripts` (what `composr git-hook` runs on branch switches)
//! must still regenerate Laravel's `bootstrap/cache/packages.php`, or a
//! package removed by the switch leaves its provider in the manifest and
//! every app boot dies with "Class ... not found".

use composr::install::{run, InstallOptions};
use serde_json::{json, Value};
use std::fs;
use std::path::Path;

const KEPT_PROVIDER: &str = "Acme\\Kept\\KeptServiceProvider";
const GONE_PROVIDER: &str = "Acme\\Gone\\GoneServiceProvider";

fn write_json(path: &Path, v: &Value) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, serde_json::to_vec_pretty(v).unwrap()).unwrap();
}

fn package(name: &str, provider: &str) -> Value {
    json!({
        "name": name,
        "version": "1.0.0",
        "type": "library",
        "dist": { "type": "path", "url": format!("packages/{}", name.split('/').nth(1).unwrap()), "reference": "abc" },
        "transport-options": { "relative": true },
        "extra": { "laravel": { "providers": [provider] } },
    })
}

fn write_lock(root: &Path, packages: Vec<Value>) {
    write_json(
        &root.join("composer.lock"),
        &json!({ "packages": packages, "packages-dev": [] }),
    );
}

/// A minimal Laravel-shaped project with two path-dist packages that each
/// register a provider, locked and installed.
fn setup(root: &Path) {
    write_json(
        &root.join("composer.json"),
        &json!({
            "name": "acme/app",
            "scripts": {
                "post-autoload-dump": [
                    "Illuminate\\Foundation\\ComposerScripts::postAutoloadDump",
                    "@php artisan package:discover --ansi"
                ]
            }
        }),
    );
    fs::write(root.join("artisan"), "<?php\n").unwrap();
    for name in ["acme/kept", "acme/gone"] {
        let dir = root.join("packages").join(name.split('/').nth(1).unwrap());
        write_json(&dir.join("composer.json"), &json!({ "name": name }));
    }
    write_lock(
        root,
        vec![
            package("acme/gone", GONE_PROVIDER),
            package("acme/kept", KEPT_PROVIDER),
        ],
    );
}

fn install(root: &Path, no_discover: bool) {
    run(InstallOptions {
        root: root.to_path_buf(),
        dev: true,
        no_scripts: true,
        dry_run: false,
        concurrency: 2,
        cache_dir: Some(root.join(".cache")),
        strict_plugins: false,
        no_composer: true,
        composer_bin: None,
        no_discover,
    })
    .unwrap();
}

fn packages_php(root: &Path) -> String {
    fs::read_to_string(root.join("bootstrap/cache/packages.php")).unwrap()
}

#[test]
fn no_scripts_install_drops_removed_package_provider() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    setup(root);

    install(root, false);
    let before = packages_php(root);
    assert!(before.contains("GoneServiceProvider"), "{before}");
    assert!(before.contains("KeptServiceProvider"), "{before}");

    // Laravel compiled its provider list from the old manifest.
    let services = root.join("bootstrap/cache/services.php");
    fs::write(&services, "<?php return ['providers' => []];\n").unwrap();

    // Branch switch: the new lock no longer has acme/gone.
    write_lock(root, vec![package("acme/kept", KEPT_PROVIDER)]);
    install(root, false);

    let after = packages_php(root);
    assert!(!after.contains("GoneServiceProvider"), "{after}");
    assert!(after.contains("KeptServiceProvider"), "{after}");
    assert!(!services.exists(), "stale services.php should be removed");
}

#[test]
fn no_scripts_install_keeps_services_php_when_manifest_unchanged() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    setup(root);
    install(root, false);

    let services = root.join("bootstrap/cache/services.php");
    fs::write(&services, "<?php return [];\n").unwrap();
    install(root, false);
    assert!(services.exists());
}

#[test]
fn no_discover_still_skips_discover_under_no_scripts() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    setup(root);

    install(root, true);
    assert!(!root.join("bootstrap/cache/packages.php").exists());

    // Seed a manifest, then remove the package with --no-discover: the
    // manifest is left exactly as it was.
    install(root, false);
    let before = packages_php(root);
    write_lock(root, vec![package("acme/kept", KEPT_PROVIDER)]);
    install(root, true);
    assert_eq!(packages_php(root), before);
}
