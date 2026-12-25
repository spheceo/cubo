use std::env;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

fn main() {
    let out = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR")).join("cubo-web");
    let _ = fs::remove_dir_all(&out);
    fs::create_dir_all(&out).expect("create embedded web dir");

    let manifest = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let dist = manifest.join("../../apps/web/dist");
    println!("cargo:rerun-if-changed={}", dist.display());
    if dist.join("index.html").is_file() {
        copy_dir(&dist, &out);
    } else {
        // Embedded like the real page, so it is served (and tested) the same.
        embed_text(
            b"<!doctype html><meta charset=utf-8><title>cubo</title>\
              <p>Build the web app first: <code>bun --filter @cubo/web build</code></p>",
            &out.join("index.html"),
        );
    }
}

fn copy_dir(src: &Path, dest: &Path) {
    for entry in fs::read_dir(src).expect("read web dist") {
        let entry = entry.expect("dist entry");
        let to = dest.join(entry.file_name());
        if entry.file_type().expect("entry type").is_dir() {
            fs::create_dir_all(&to).expect("create dest dir");
            copy_dir(&entry.path(), &to);
        } else {
            embed(&entry.path(), &to);
        }
    }
}

fn embed(src: &Path, dest: &Path) {
    let text = src
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            matches!(extension, "js" | "mjs" | "css" | "html" | "svg" | "json" | "webmanifest" | "map" | "txt")
        });
    if !text {
        fs::copy(src, dest).expect("copy web file");
        return;
    }
    embed_text(&fs::read(src).expect("read web file"), dest);
}

/// Text is embedded gzipped (`name.gz` instead of `name`): a third of the
/// size in the binary, and sent as it is to every browser.
fn embed_text(text: &[u8], dest: &Path) {
    let mut name = dest.file_name().expect("file name").to_owned();
    name.push(".gz");
    let file = fs::File::create(dest.with_file_name(name)).expect("create web file");
    let mut gzip = flate2::write::GzEncoder::new(file, flate2::Compression::best());
    gzip.write_all(text)
        .and_then(|()| gzip.finish().map(drop))
        .expect("compress web file");
}
