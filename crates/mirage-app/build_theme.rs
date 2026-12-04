//! Reuse Slint's bundled Fluent widgets with Mirage's application-owned palette.
use i_slint_compiler::{fileaccess, lexer, parser::SyntaxKind};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

pub fn configuration() -> slint_build::CompilerConfiguration {
    // Upstream widgets use internal interfaces. This build script is still single-threaded.
    unsafe { std::env::set_var("SLINT_ENABLE_EXPERIMENTAL_FEATURES", "1") };
    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("build output directory"))
        .join("mirage-widgets");
    copy_widgets(&out);
    println!("cargo:rerun-if-changed=build_theme.rs");
    println!("cargo:rerun-if-changed=ui/theme/fluent-palette.slint");
    let theme = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("manifest directory"))
        .join("ui/components/theme.slint");
    slint_build::CompilerConfiguration::new()
        .with_style("fluent".into())
        .with_include_paths(vec![out.join("fluent")])
        .with_library_paths(HashMap::from([("mirage-theme".into(), theme)]))
}

fn copy_widgets(out: &Path) {
    let mut pending = vec![PathBuf::from("builtin:/fluent/std-widgets.slint")];
    let mut copied = BTreeSet::new();
    while let Some(path) = pending.pop() {
        let file = fileaccess::load_file(&path).expect("bundled Slint widget exists");
        if !copied.insert(file.canon_path.clone()) {
            continue;
        }
        let relative = file
            .canon_path
            .strip_prefix("builtin:/")
            .expect("bundled widget path");
        let destination = out.join(relative);
        let mut bytes = file.read().into_owned();
        if path
            .extension()
            .is_some_and(|extension| extension == "slint")
        {
            let source = String::from_utf8(bytes).expect("UTF-8 Slint widget");
            pending.extend(dependencies(&file.canon_path, &source));
            bytes = if relative == Path::new("fluent/styling.slint") {
                replace_palette(source).into_bytes()
            } else {
                source.into_bytes()
            };
        }
        std::fs::create_dir_all(destination.parent().expect("widget parent"))
            .expect("create generated widget directory");
        fileaccess::write_file_if_changed(&destination, &bytes).expect("write generated widget");
    }
    assert!(
        copied.contains(Path::new("builtin:/fluent/styling.slint")),
        "Fluent palette missing"
    );
}

fn dependencies(path: &Path, source: &str) -> Vec<PathBuf> {
    lexer::lex(source)
        .into_iter()
        .filter(|token| token.kind == SyntaxKind::StringLiteral)
        .filter_map(|token| {
            let name = token.text.trim_matches('"');
            let extension = Path::new(name).extension()?.to_str()?;
            if !matches!(extension, "slint" | "svg" | "png" | "ttf") {
                return None;
            }
            let relative = path.parent().expect("widget parent").join(name);
            let file = fileaccess::load_file(&relative)
                .or_else(|| fileaccess::load_file(&Path::new("builtin:/fluent").join(name)))
                .unwrap_or_else(|| panic!("missing bundled widget dependency {name}"));
            Some(file.canon_path)
        })
        .collect()
}

fn replace_palette(mut source: String) -> String {
    let start = source
        .find("export global FluentPalette {")
        .expect("Fluent palette declaration");
    let end = source
        .find("export global Icons {")
        .expect("Fluent palette end");
    assert!(start < end, "unexpected Fluent palette layout");
    source.replace_range(start..end, include_str!("ui/theme/fluent-palette.slint"));
    source.insert_str(0, "import { Theme } from \"@mirage-theme\";\n");
    assert!(
        !source.contains("accentify"),
        "system accent binding must be removed"
    );
    source
}
