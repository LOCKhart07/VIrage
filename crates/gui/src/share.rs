// SPDX-License-Identifier: GPL-3.0-or-later
//! One explicit series per archive. Never walk or write into the source tree.
use crate::{ReportArgs, VerifyArgs, build_report, now_utc, verify_folder};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use tempfile::{NamedTempFile, TempDir};
use virage_model::{folder, privacy, report, series};
use zip::{ZipArchive, ZipWriter, write::SimpleFileOptions};

const MAX_FILES: usize = 512;
const MAX_BYTES: u64 = 512 * 1024 * 1024;
type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

pub struct Preview {
    _temp: TempDir,
    zip: PathBuf,
    pub files: Vec<(String, u64)>,
    pub bytes: u64,
}
impl Preview {
    pub fn save(&self, out: &Path) -> Result<()> {
        if !is_zip(out) {
            return Err("Use a .zip file name".into());
        }
        let mut file = NamedTempFile::new_in(
            out.parent()
                .filter(|d| !d.as_os_str().is_empty())
                .unwrap_or(Path::new(".")),
        )?;
        std::io::copy(&mut fs::File::open(&self.zip)?, &mut file)?;
        file.as_file().sync_all()?;
        if let Err(e) = file.persist_noclobber(out) {
            if e.error.kind() == std::io::ErrorKind::AlreadyExists {
                return Err("This ZIP already exists. Choose a different name. No file was replaced.".into());
            }
            return Err(e.into());
        }
        Ok(())
    }
}
pub fn is_zip(path: &Path) -> bool {
    path.extension()
        .is_some_and(|s| s.eq_ignore_ascii_case("zip"))
}

fn safe_name(name: &str) -> bool {
    match name {
        "series_summary.json" | "report.html" => true,
        _ if name.ends_with(".png") => report::valid_snapshot_filename(name),
        _ if name.ends_with(".json") => folder::run_number(name).is_some(),
        _ if name.ends_with(".csv") => {
            folder::run_number(&format!("{}.json", &name[..name.len() - 4])).is_some()
        }
        _ if name.ends_with(".flight") => report::valid_snapshot_filename(&format!("{name}.png")),
        _ => false,
    }
}
fn regular(path: &Path) -> Result<u64> {
    let meta = fs::symlink_metadata(path)?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return Err("Cannot share a reparse point".into());
        }
    }
    if !meta.is_file() {
        return Err("Only regular result files can be shared".into());
    }
    Ok(meta.len())
}
fn listing(root: &Path) -> Result<Vec<(String, u64)>> {
    let mut list = Vec::new();
    let mut total = 0;
    for file in fs::read_dir(root)? {
        let file = file?;
        let name = file
            .file_name()
            .into_string()
            .map_err(|_| "Invalid filename")?;
        if !safe_name(&name) {
            return Err("Unexpected file in staged series".into());
        }
        let size = regular(&file.path())?;
        if size > MAX_BYTES - total || list.len() >= MAX_FILES {
            return Err("Series is too large to share".into());
        }
        total += size;
        list.push((name, size));
    }
    list.sort();
    Ok(list)
}

// A fresh private directory contains only regular files from the allowlist.
// The archive never supplies path components, access modes or symlink targets.
pub fn verify_zip(path: &Path, args: &VerifyArgs) -> Result<(String, bool)> {
    if regular(path)? > MAX_BYTES {
        return Err("ZIP exceeds the 512 MiB limit".into());
    }
    let mut zip = ZipArchive::new(fs::File::open(path)?)?;
    if zip.len() > MAX_FILES {
        return Err("Too many files in ZIP".into());
    }
    let tmp = TempDir::new()?;
    let mut remaining = MAX_BYTES;
    let mut names = BTreeSet::new();
    for i in 0..zip.len() {
        let mut e = zip.by_index(i)?;
        let name = e.name().to_owned();
        if !e.is_file()
            || e.is_symlink()
            || !safe_name(&name)
            || !names.insert(name.to_ascii_lowercase())
            || e.size() > remaining
        {
            return Err("Invalid, repeated or oversized entry in the series ZIP".into());
        }
        let mut f = fs::File::create_new(tmp.path().join(name))?;
        let size = e.size();
        let actual = std::io::copy(&mut e.by_ref().take(size + 1), &mut f)?;
        if actual != size {
            return Err("ZIP entry size mismatch".into());
        }
        remaining -= actual;
    }
    if !names.contains("series_summary.json") {
        return Err("Missing series_summary.json".into());
    }
    verify_folder(tmp.path(), args).map_err(|e| e.0.into())
}

// Do not look up the local account or computer. This series may come from
// someone else's PC. Remove identifying fields at source, wherever recorded.
fn scrub(doc: &mut Value) {
    match doc {
        Value::String(s) => {
            if privacy::has_absolute_path(s) {
                *s = "[path removed]".into();
            }
        }
        Value::Array(values) => {
            for v in values {
                scrub(v);
            }
        }
        Value::Object(map) => {
            map.retain(|key, _| {
                let key = key.to_ascii_lowercase().replace(['_', '-', ' '], "");
                !matches!(
                    key.as_str(),
                    "user"
                        | "username"
                        | "account"
                        | "accountname"
                        | "computer"
                        | "computername"
                        | "hostname"
                        | "pcname"
                        | "machine"
                        | "machinename"
                        | "home"
                        | "homedir"
                        | "userprofile"
                        | "profilepath"
                )
            });
            for v in map.values_mut() {
                scrub(v);
            }
        }
        _ => {}
    }
}
fn copy_entry(root: &Path, stage: &Path, name: &str, left: &mut u64) -> Result<()> {
    if !safe_name(name) {
        return Err("Invalid result file reference".into());
    }
    let dst = stage.join(name);
    if dst.exists() {
        return Ok(());
    }
    let src = root.join(name);
    let len = regular(&src)?;
    if len > *left {
        return Err("Series exceeds the 512 MiB limit".into());
    }
    let mut dst = fs::File::create_new(dst)?;
    if std::io::copy(&mut fs::File::open(src)?.take(len + 1), &mut dst)? != len {
        return Err("A source file changed during export".into());
    }
    *left -= len;
    Ok(())
}
pub fn prepare(dir: &Path, images: bool) -> Result<Preview> {
    let tmp = TempDir::new()?;
    let root = tmp.path().join("Series");
    fs::create_dir(&root)?;
    let mut left = MAX_BYTES;
    let mut names = BTreeSet::new();
    for entry in fs::read_dir(dir)? {
        let name = entry?.file_name().to_string_lossy().to_string();
        if folder::run_number(&name).is_none() {
            continue;
        }
        if names.len() >= 101 || !names.insert(name.clone()) {
            return Err("More than 101 runs".into());
        }
        copy_entry(dir, &root, &name, &mut left)?;
        copy_entry(dir, &root, &name.replace(".json", ".csv"), &mut left)?;
        let doc: Value = serde_json::from_slice(&fs::read(root.join(&name))?)?;
        if let Some(route) = doc
            .pointer("/route/file")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            if !route.ends_with(".flight") || !safe_name(route) {
                return Err("Expected a plain .flight name".into());
            }
            if dir.join(route).try_exists()? {
                copy_entry(dir, &root, route, &mut left)?;
            }
        }
        if let Some(items) = doc.pointer("/snapshots/items").and_then(Value::as_array) {
            for item in items {
                let name = item["file"].as_str().ok_or("Missing picture name")?;
                if !report::valid_snapshot_filename(name) {
                    return Err("Invalid picture name".into());
                }
                copy_entry(dir, &root, name, &mut left)?;
            }
        }
    }
    copy_entry(dir, &root, "series_summary.json", &mut left)?;
    let check = || -> Result<()> {
        let (log, ok) = verify_folder(&root, &VerifyArgs::default()).map_err(|e| e.0)?;
        if !ok {
            return Err(format!(
                "Series did not verify: {}",
                log.lines()
                    .find(|line| line.contains("[FAIL]"))
                    .unwrap_or("check source files")
            )
            .into());
        }
        Ok(())
    };
    // Never use redaction or a new checksum to make a failed source appear valid.
    check()?;
    let summary: Value = serde_json::from_slice(&fs::read(root.join("series_summary.json"))?)?;
    let planned = u32::try_from(
        summary["runs_planned"]
            .as_u64()
            .ok_or("Missing run count")?,
    )?;
    let (mut docs, bad) = folder::run_documents(&root);
    if !bad.is_empty() || docs.len() != names.len() {
        return Err("Run list changed".into());
    }
    let id = format!(
        "shared-{}",
        &report::sha256_hex(&fs::read(root.join("series_summary.json"))?)[..16]
    );
    let mut prewarm = None;
    for (name, doc) in &mut docs {
        scrub(doc);
        doc["run"]["series_id"] = json!(id);
        doc["run"]["label"] = json!("");
        doc["notes"] = json!(["Shared copy · local identifiers and notes removed."]);
        doc["system"]["host_exe"] = json!("port.exe");
        if doc
            .get("invalid_reason")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
        {
            doc["invalid_reason"] = json!("Invalid measurement. See original for details.");
        }
        if !images && doc.get("snapshots").is_some() {
            doc["snapshots"] = Value::Null;
        }
        if let Some(hash) = &prewarm
            && let Some(field) = doc.pointer_mut("/settings/prewarm/report_sha256")
        {
            *field = json!(hash);
        }
        let hash = report::report_sha256(doc);
        doc["integrity"]["report_sha256"] = json!(hash);
        if name == "prewarm.json" {
            prewarm = Some(hash);
        }
        fs::write(root.join(name), serde_json::to_vec_pretty(&doc)?)?;
    }
    if !images {
        for (name, _) in listing(&root)? {
            if name.ends_with(".png") {
                fs::remove_file(root.join(name))?;
            }
        }
    }
    let notes = vec![format!(
        "VIrage share copy. Personal identifiers filtered, hashes regenerated. Screenshots requested: {images}."
    )];
    let new_summary = series::series_summary(&docs, planned, notes);
    fs::write(
        root.join("series_summary.json"),
        serde_json::to_vec_pretty(&new_summary)?,
    )?;
    check()?;
    let (page, passed, total, problems) = build_report(
        &ReportArgs {
            folders: vec![root.clone()],
            out: None,
        },
        &now_utc(),
    )
    .map_err(|e| e.0)?;
    if passed != total || problems != 0 {
        return Err("Cannot share an incomplete report".into());
    }
    fs::write(root.join("report.html"), page)?;
    let files = listing(&root)?;
    let zip = tmp.path().join("share.zip");
    let mut writer = ZipWriter::new(fs::File::create_new(&zip)?);
    for (name, _) in &files {
        let data = fs::read(root.join(name))?;
        writer.start_file(
            name,
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated),
        )?;
        writer.write_all(&data)?;
    }
    let bytes = writer.finish()?.metadata()?.len();
    if !verify_zip(&zip, &VerifyArgs::default())?.1 {
        return Err("ZIP did not verify".into());
    }
    Ok(Preview {
        _temp: tmp,
        zip,
        files,
        bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::write_series_fixture;

    #[test]
    fn private_series_round_trip_keeps_originals_and_images_are_opt_in() {
        let src = TempDir::new().unwrap();
        let dir = src.path();
        let mut docs = write_series_fixture(dir, 54.);
        let secrets = [
            "FakeAccount324",
            "Desktop-test97",
            r"C:\Users\FakeAccount324",
        ]
        .map(String::from);
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        png.extend_from_slice(&1u32.to_be_bytes());
        png.extend_from_slice(&1u32.to_be_bytes());
        png.resize(33, 0);
        fs::write(dir.join("shot.png"), &png).unwrap();
        let d = &mut docs[0].1;
        d["notes"] = json!(["Tester FAKEACCOUNT324 on Desktop-test97"]);
        d["run"]["label"] = json!("FakeAccount324");
        d["system"]["computer_name"] = json!("Desktop-test97");
        d["snapshots"] = json!({"enabled":true,"status":"ok","items":[{"file":"shot.png","width":1,"height":1,"sha256":report::sha256_hex(&png),"pose_index":0,"t_s":1.}]});
        d["integrity"]["report_sha256"] = json!(report::report_sha256(d));
        let original = serde_json::to_vec_pretty(d).unwrap();
        let file = dir.join(&docs[0].0);
        fs::write(&file, &original).unwrap();
        let sum = series::series_summary(&docs, 2, vec!["FakeAccount324".into()]);
        fs::write(
            dir.join("series_summary.json"),
            serde_json::to_vec(&sum).unwrap(),
        )
        .unwrap();
        for other in [
            "report.html",
            "save.bin",
            "dump.dmp",
            "game.exe",
            "other.png",
        ] {
            fs::write(dir.join(other), "FakeAccount324").unwrap();
        }
        let target = TempDir::new().unwrap();
        for shots in [false, true] {
            let preview = prepare(dir, shots).unwrap();
            let out = target.path().join(format!("share-{shots}.zip"));
            preview.save(&out).unwrap();
            let original = fs::read(&out).unwrap();
            let err = preview.save(&out).unwrap_err();
            assert!(err.to_string().contains("already exists"), "{err}");
            assert_eq!(fs::read(&out).unwrap(), original);
            assert!(verify_zip(&out, &VerifyArgs::default()).unwrap().1);
            let mut z = ZipArchive::new(fs::File::open(&out).unwrap()).unwrap();
            assert_eq!(z.file_names().any(|name| name == "shot.png"), shots);
            for i in 0..z.len() {
                let mut f = z.by_index(i).unwrap();
                assert!(safe_name(f.name()) && f.name() != "other.png");
                let mut buf = Vec::new();
                f.read_to_end(&mut buf).unwrap();
                let text = String::from_utf8_lossy(&buf).to_lowercase();
                for s in &secrets {
                    assert!(!text.contains(&s.to_lowercase()));
                }
                if f.name() == "report.html" {
                    assert_eq!(text.contains("id=\"proof-0-0\""), shots);
                }
            }
        }
        assert_eq!(fs::read(&file).unwrap(), original);
        assert!(fs::read_to_string(dir.join("report.html")).unwrap() == "FakeAccount324");
        fs::write(dir.join("run_01.csv"), "changed").unwrap();
        assert!(prepare(dir, false).is_err());
        let mut cleaned =
            json!({"field":r"C:\Users\FakeAccount324\folder\file.bin","pc_name":"Desktop-test97"});
        scrub(&mut cleaned);
        assert_eq!(cleaned, json!({"field":"[path removed]"}));
    }

    #[test]
    fn archive_entry_names_are_flat_and_limited_to_results() {
        for name in [
            "../run_01.json",
            "nested/run_01.csv",
            "run_02.json:ads",
            "con.flight",
            "readme.txt",
            "game.exe",
            "save.bin",
            "dump.dmp",
            "/report.html",
        ] {
            assert!(!safe_name(name), "{name}");
        }
        let dir = TempDir::new().unwrap();
        let zip = dir.path().join("bad.zip");
        let mut w = ZipWriter::new(fs::File::create_new(&zip).unwrap());
        w.start_file("../run_01.json", SimpleFileOptions::default())
            .unwrap();
        w.finish().unwrap();
        assert!(verify_zip(&zip, &VerifyArgs::default()).is_err());
    }
}
