// Build script: compile the app's GSettings schema and the
// gettext catalogs into the build output so settings.rs and i18n.rs can
// EMBED them — the app is unpackaged (no root, nothing installed to
// /usr/share/glib-2.0/schemas), so both travel inside the binary and are
// materialized to per-user locations at runtime (see settings.rs).
//
// If glib-compile-schemas is missing the output is an EMPTY
// gschemas.compiled + a cargo warning: settings.rs then falls back to
// the interim JSON store — the fallback path keeps working; but
// the settings unit tests fail loudly, so a broken toolchain never
// degrades silently into a half-migrated store. msgfmt behaves the same
// way for the catalogs (empty .mo = English everywhere, and the i18n
// coverage test goes red).
use std::env;
use std::fs;
use std::path::Path;
use std::process::Command;

fn main() {
    let out_dir = env::var("OUT_DIR").expect("OUT_DIR");
    let schemas_dir = Path::new(&out_dir).join("schemas");
    fs::create_dir_all(&schemas_dir).expect("create schemas dir");

    let manifest = env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR");
    let src = Path::new(&manifest)
        .join("data")
        .join("com.gestalt.re.gschema.xml");
    let dst = schemas_dir.join("com.gestalt.re.gschema.xml");
    fs::copy(&src, &dst).expect("copy the schema source");
    println!("cargo:rerun-if-changed=data/com.gestalt.re.gschema.xml");

    let compiled = schemas_dir.join("gschemas.compiled");
    let status = Command::new("glib-compile-schemas")
        .arg("--strict")
        .arg(&schemas_dir)
        .status();
    match status {
        Ok(s) if s.success() => {}
        Ok(s) => {
            println!(
                "cargo:warning=glib-compile-schemas failed ({s}); the GSettings store is unavailable — JSON fallback in effect"
            );
            fs::write(&compiled, b"").expect("write empty compiled schema");
        }
        Err(e) => {
            println!(
                "cargo:warning=glib-compile-schemas not runnable ({e}); the GSettings store is unavailable — JSON fallback in effect"
            );
            fs::write(&compiled, b"").expect("write empty compiled schema");
        }
    }

    // Compile the Lucide symbolic icons into a GResource bundle. GTK's
    // icon theme can then recolor them for the active color scheme.
    let resource_xml = Path::new(&manifest)
        .join("data")
        .join("re-gestalt.gresource.xml");
    let resource_bundle = Path::new(&out_dir).join("re-gestalt.gresource");
    println!("cargo:rerun-if-changed=data/re-gestalt.gresource.xml");
    for icon in [
        "re-gestalt-scan-search-symbolic.svg",
        "re-gestalt-message-square-text-symbolic.svg",
        "re-gestalt-eraser-symbolic.svg",
    ] {
        println!("cargo:rerun-if-changed=data/icons/{icon}");
    }
    let resource_ready = match Command::new("glib-compile-resources")
        .arg("--sourcedir")
        .arg(Path::new(&manifest).join("data"))
        .arg("--target")
        .arg(&resource_bundle)
        .arg(&resource_xml)
        .status()
    {
        Ok(status) if status.success() => true,
        Ok(status) => {
            println!(
                "cargo:warning=glib-compile-resources failed ({status}); using fallback icons"
            );
            false
        }
        Err(error) => {
            println!(
                "cargo:warning=glib-compile-resources not runnable ({error}); using fallback icons"
            );
            false
        }
    };
    if !resource_ready {
        fs::write(&resource_bundle, b"").expect("write empty icon resource bundle");
    }

    // Compile the gettext catalogs (data/po/<lang>.po ->
    // OUT_DIR/po/<lang>.mo) and extract the source pot for the coverage
    // test (xgettext over the UI sources, keywords = the i18n helpers).
    let po_out = Path::new(&out_dir).join("po");
    fs::create_dir_all(&po_out).expect("create po dir");
    let po_dir = Path::new(&manifest).join("data").join("po");
    if let Ok(entries) = fs::read_dir(&po_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("po") {
                continue;
            }
            let lang = path.file_stem().unwrap().to_string_lossy().to_string();
            println!("cargo:rerun-if-changed=data/po/{lang}.po");
            let mo = po_out.join(format!("{lang}.mo"));
            let status = Command::new("msgfmt")
                .arg("-c")
                .arg("-o")
                .arg(&mo)
                .arg(&path)
                .status();
            match status {
                Ok(s) if s.success() => {}
                Ok(s) => {
                    println!(
                        "cargo:warning=msgfmt failed for {lang}.po ({s}) — that locale degrades to English"
                    );
                    fs::write(&mo, b"").expect("write empty mo");
                }
                Err(e) => {
                    println!(
                        "cargo:warning=msgfmt not runnable ({e}) — every locale degrades to English"
                    );
                    fs::write(&mo, b"").expect("write empty mo");
                }
            }
        }
    }
    let pot = po_out.join("re-gestalt.pot");
    let mut xgettext = Command::new("xgettext");
    xgettext
        .arg("--language=Rust")
        .arg("--keyword=tr:1")
        .arg("--keyword=t_fmt:1")
        .arg("--keyword=label:2")
        .arg("--keyword=label_fmt:2")
        .arg("--keyword=button:2")
        .arg("--keyword=toggle:2")
        .arg("--keyword=placeholder:2")
        .arg("--keyword=tooltip:2")
        .arg("--keyword=window_title:2")
        .arg("--keyword=dialog:2")
        .arg("--keyword=dialog_body:2")
        .arg("--keyword=step_row:2")
        .arg("--keyword=set_status:1")
        .arg("--keyword=set_status:2")
        .arg("--keyword=tooltip_fmt:2")
        .arg("--keyword=dialog_heading:2")
        .arg("--keyword=resp:2")
        .arg("--keyword=msg:1")
        .arg("--keyword=present_error:2")
        .arg("--keyword=set_instruct_status:2")
        .arg("--keyword=set_plan_status:2")
        .arg("--keyword=set_variant_status:2")
        .arg("--keyword=set_rationale_status:2")
        .arg("--keyword=append_rationale_value:2")
        .arg("--keyword=append_readonly_rationale_text:2")
        .arg("--keyword=set_critique_status:2")
        .arg("--keyword=row_title:2")
        .arg("--keyword=row_title_fmt:2")
        .arg("--keyword=row_subtitle:2")
        .arg("--keyword=page_title:2")
        .arg("--keyword=group_title:2")
        .arg("--keyword=dialog_title:2")
        .arg("--keyword=msgid:1")
        .arg("--keyword=rule:2")
        .arg("--keyword=result:3")
        .arg("--keyword=semantic_result:2")
        .arg("-o")
        .arg(&pot);
    for file in [
        "src/main.rs",
        "src/editor_win.rs",
        "src/settings_win.rs",
        "src/logger.rs",
        "src/profiles.rs",
        "src/contracts.rs",
        "src/critique.rs",
        "src/recipes.rs",
        "src/tone.rs",
        "src/model_routing.rs",
    ] {
        // Re-run the extraction when a UI source changes (the pot feeds
        // the coverage test).
        println!("cargo:rerun-if-changed={file}");
        xgettext.arg(Path::new(&manifest).join(file));
    }
    match xgettext.status() {
        Ok(s) if s.success() => {}
        s => println!("cargo:warning=xgettext failed ({s:?}) — the i18n coverage test cannot run"),
    }

    // The About page's build stamp. Best effort: no git (or a
    // detached source copy) compiles as "unknown".
    match Command::new("git")
        .args(["rev-parse", "--short", "HEAD"])
        .current_dir(&manifest)
        .output()
    {
        Ok(o) if o.status.success() => {
            let sha = String::from_utf8_lossy(&o.stdout).trim().to_string();
            println!("cargo:rustc-env=GIT_COMMIT={sha}");
            match Command::new("git")
                .args(["rev-parse", "--git-dir"])
                .current_dir(&manifest)
                .output()
            {
                Ok(g) if g.status.success() => {
                    // A worktree's .git FILE points elsewhere — the HEAD
                    // that actually changes lives inside the git dir.
                    let dir = String::from_utf8_lossy(&g.stdout).trim().to_string();
                    let head = Path::new(&dir).join("HEAD");
                    let head = if head.is_absolute() {
                        head
                    } else {
                        Path::new(&manifest).join(head)
                    };
                    println!("cargo:rerun-if-changed={}", head.display());
                }
                _ => {}
            }
        }
        _ => println!("cargo:rustc-env=GIT_COMMIT=unknown"),
    }
}
