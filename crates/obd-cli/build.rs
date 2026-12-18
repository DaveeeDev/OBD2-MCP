//! Embeds default `profiles/**/*.yaml` and `config/*.example.yaml` into `obd-mcp`
//! so `obd-mcp setup` can initialize a standalone user installation without `git`.

use std::env;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

fn collect_yaml_files(current: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(current) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    for path in paths {
        if path.is_dir() {
            collect_yaml_files(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("yaml") {
            out.push(path);
        }
    }
}

fn main() {
    let Ok(manifest_dir) = env::var("CARGO_MANIFEST_DIR") else {
        return;
    };
    let Ok(out_dir) = env::var("OUT_DIR") else {
        return;
    };
    let workspace_root = PathBuf::from(&manifest_dir)
        .parent()
        .and_then(Path::parent)
        .map_or_else(|| PathBuf::from(&manifest_dir), Path::to_path_buf);

    let profiles_dir = workspace_root.join("profiles");
    let config_dir = workspace_root.join("config");

    println!("cargo:rerun-if-changed={}", profiles_dir.display());
    println!("cargo:rerun-if-changed={}", config_dir.display());

    let mut files = Vec::new();
    collect_yaml_files(&profiles_dir, &mut files);
    for example in ["server.example.yaml", "vehicle_context.example.yaml"] {
        let p = config_dir.join(example);
        if p.is_file() {
            files.push(p);
        }
    }

    let mut code = String::from("pub const EMBEDDED_ASSETS: &[(&str, &str)] = &[\n");
    for abs_path in files {
        println!("cargo:rerun-if-changed={}", abs_path.display());
        let Ok(rel) = abs_path.strip_prefix(&workspace_root) else {
            continue;
        };
        let rel_posix = rel.to_string_lossy().replace('\\', "/");
        let abs_str = abs_path.to_string_lossy();
        let _ = writeln!(code, "    ({rel_posix:?}, include_str!({abs_str:?})),");
    }
    code.push_str("];\n");

    let dest = PathBuf::from(out_dir).join("embedded_assets.rs");
    let _ = fs::write(dest, code);
}
