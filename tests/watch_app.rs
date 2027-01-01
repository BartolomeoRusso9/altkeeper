//! IPAs with an embedded Apple Watch app (#52).

use isideload::sideload::application::{inspect_ipa, Application};
use plist::{Dictionary, Value};
use std::{io::Write, path::Path};

const MAIN: &str = "com.example.app";

fn info(id: &str) -> Dictionary {
    let mut info = Dictionary::new();
    info.insert("CFBundleIdentifier".into(), id.into());
    info
}

fn write_bundle(path: &Path, info: &Dictionary) {
    std::fs::create_dir_all(path).unwrap();
    plist::to_file_xml(path.join("Info.plist"), info).unwrap();
}

fn extension_info(id: &str, watch_app_id: &str) -> Dictionary {
    let mut attributes = Dictionary::new();
    attributes.insert("WKAppBundleIdentifier".into(), watch_app_id.into());
    let mut extension = Dictionary::new();
    extension.insert("NSExtensionAttributes".into(), Value::Dictionary(attributes));
    let mut info = info(id);
    info.insert("NSExtension".into(), Value::Dictionary(extension));
    info
}

/// iPhone app with a widget, and a Watch app with a complication and a legacy WatchKit
/// extension that nests one more extension.
fn app_with_watch(root: &Path) -> std::path::PathBuf {
    let app = root.join("Test.app");
    write_bundle(&app, &info(MAIN));
    write_bundle(&app.join("PlugIns/Widget.appex"), &info("com.example.app.widget"));
    let watch = app.join("Watch/WatchApp.app");
    let mut watch_info = info("com.example.app.watch");
    watch_info.insert("WKCompanionAppBundleIdentifier".into(), MAIN.into());
    write_bundle(&watch, &watch_info);
    // An executable called `Watch` must not be taken for a Watch directory.
    std::fs::write(watch.join("Watch"), b"executable").unwrap();
    write_bundle(
        &watch.join("PlugIns/Complication.appex"),
        &info("com.example.app.watch.complication"),
    );
    let legacy = watch.join("PlugIns/Kit.appex");
    write_bundle(&legacy, &extension_info("com.example.app.watch.kit", "com.example.app.watch"));
    write_bundle(&legacy.join("PlugIns/Inner.appex"), &info("com.example.app.watch.kit.inner"));
    app
}

/// Every identifier and companion reference on disk, after writing the Info.plist files.
fn read(app: &Path, bundle: &str, key: &str) -> String {
    let info: Dictionary = plist::from_file(app.join(bundle).join("Info.plist")).unwrap();
    let value = if key == "WKAppBundleIdentifier" {
        info["NSExtension"].as_dictionary().unwrap()["NSExtensionAttributes"]
            .as_dictionary()
            .unwrap()[key]
            .clone()
    } else {
        info[key].clone()
    };
    value.into_string().unwrap()
}

fn assert_identity(app: &Path, main: &str) {
    for (bundle, suffix) in [
        ("Watch/WatchApp.app", ".watch"),
        ("Watch/WatchApp.app/PlugIns/Complication.appex", ".watch.complication"),
        ("Watch/WatchApp.app/PlugIns/Kit.appex", ".watch.kit"),
        ("Watch/WatchApp.app/PlugIns/Kit.appex/PlugIns/Inner.appex", ".watch.kit.inner"),
    ] {
        assert_eq!(read(app, bundle, "CFBundleIdentifier"), format!("{main}{suffix}"));
    }
    assert_eq!(read(app, "Watch/WatchApp.app", "WKCompanionAppBundleIdentifier"), main);
    assert_eq!(
        read(app, "Watch/WatchApp.app/PlugIns/Kit.appex", "WKAppBundleIdentifier"),
        format!("{main}.watch")
    );
}

#[test]
fn custom_id_then_team_rewrite_covers_the_watch_bundles() {
    let dir = tempfile::tempdir().unwrap();
    let app_dir = app_with_watch(dir.path());
    let mut app = Application::new(app_dir.clone()).unwrap();

    app.apply_install_identity(None, Some("org.custom.copy")).unwrap();
    assert_identity(&app_dir, "org.custom.copy");

    app.update_bundle_id("org.custom.copy", "org.custom.copy.TEAM123").unwrap();
    app.bundle.write_info().unwrap();
    for extension in app.bundle.app_extensions_mut() {
        extension.write_info().unwrap();
    }
    app.bundle
        .try_for_each_watch_bundle_mut(&mut |watch| watch.write_info())
        .unwrap();
    assert_identity(&app_dir, "org.custom.copy.TEAM123");
    assert_eq!(
        read(&app_dir, "PlugIns/Widget.appex", "CFBundleIdentifier"),
        "org.custom.copy.TEAM123.widget"
    );
    assert_eq!(app.bundle.watch_bundles().len(), 4);
}

#[test]
fn watch_bundle_outside_the_main_id_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let app_dir = app_with_watch(dir.path());
    write_bundle(
        &app_dir.join("Watch/WatchApp.app/PlugIns/Complication.appex"),
        &info("org.other.complication"),
    );
    let mut app = Application::new(app_dir).unwrap();
    assert!(app.update_bundle_id(MAIN, "com.example.app.TEAM123").is_err());
}

#[test]
fn an_unselected_watch_app_is_removed() {
    let dir = tempfile::tempdir().unwrap();
    let app_dir = app_with_watch(dir.path());
    let mut app = Application::new(app_dir.clone()).unwrap();

    app.retain_extensions(&["com.example.app.watch".into()]).unwrap();
    assert_eq!(app.bundle.watch_bundles().len(), 4);
    assert!(app.bundle.app_extensions().is_empty());

    app.retain_extensions(&[]).unwrap();
    assert!(app.bundle.watch_bundles().is_empty());
    assert!(!app_dir.join("Watch").exists());
}

#[test]
fn inspection_counts_the_app_ids_of_a_watch_app_in_any_order() {
    let entries = [
        ("Payload/Test.app/Info.plist", MAIN),
        ("Payload/Test.app/PlugIns/Widget.appex/Info.plist", "com.example.app.widget"),
        ("Payload/Test.app/Watch/WatchApp.app/Info.plist", "com.example.app.watch"),
        ("Payload/Test.app/Watch/WatchApp.app/PlugIns/A.appex/Info.plist", "a"),
        ("Payload/Test.app/Watch/WatchApp.app/PlugIns/A.appex/PlugIns/B.appex/Info.plist", "b"),
        ("Payload/Test.app/Watch/WatchApp.app/Frameworks/C.framework/Info.plist", "c"),
    ];
    for reverse in [false, true] {
        let mut ordered = entries.to_vec();
        if reverse {
            ordered.reverse();
        }
        let file = tempfile::NamedTempFile::new().unwrap();
        let mut zip = zip::ZipWriter::new(file.reopen().unwrap());
        for (name, id) in ordered {
            zip.start_file(name, zip::write::SimpleFileOptions::default()).unwrap();
            let mut bytes = Vec::new();
            plist::to_writer_xml(&mut bytes, &info(id)).unwrap();
            zip.write_all(&bytes).unwrap();
        }
        zip.finish().unwrap();

        let listed: Vec<_> = inspect_ipa(file.path())
            .unwrap()
            .extensions
            .into_iter()
            .map(|e| (e.bundle_id, e.name, e.watch_app, e.app_ids))
            .collect();
        assert_eq!(
            listed,
            [
                ("com.example.app.watch".to_string(), "WatchApp".to_string(), true, 3),
                ("com.example.app.widget".to_string(), "Widget".to_string(), false, 1),
            ]
        );
    }
}
