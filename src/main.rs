use serde::{de::DeserializeOwned, Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, env, fs, io::Read, path::{Component, Path, PathBuf}, process::Command};

const ROOT: &str = "/data/user_de/0/com.android.shell/files";
type Res<T> = Result<T, Box<dyn std::error::Error>>;

#[derive(Serialize, Deserialize, Clone)]
struct Pkg { version: String, #[serde(default)] desc: String, file: String, sha256: String }
#[derive(Serialize, Deserialize)]
struct Meta { packages: BTreeMap<String, Pkg> }
#[derive(Serialize, Deserialize)]
struct Source { mirror: String, channel: String, meta: Meta }
#[derive(Serialize, Deserialize)]
struct Installed { version: String, channel: String, files: Vec<String> }
type Db = BTreeMap<String, Installed>;
/// An unfinished install. One tab separated line in broken.txt: name, version, channel, source, files...
struct Broken { version: String, channel: String, source: String, files: Vec<String> }
type BrokenDb = BTreeMap<String, Broken>;
const BROKEN: &str = "etc/bin/broken.txt";

fn load_broken() -> Res<BrokenDb> {
    let s = match fs::read_to_string(path(BROKEN)) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e.into()),
    };
    let mut out = BrokenDb::new();
    for line in s.lines() {
        let f: Vec<&str> = line.split('\t').collect();
        if f.len() < 4 { return Err(format!("bad line in {BROKEN}: {line}").into()); }
        out.insert(f[0].into(), Broken { version: f[1].into(), channel: f[2].into(), source: f[3].into(),
            files: f[4..].iter().map(|x| x.to_string()).collect() });
    }
    Ok(out)
}
fn save_broken(b: &BrokenDb) -> Res<()> {
    let mut s = String::new();
    for (n, i) in b {
        let mut f = vec![n.as_str(), &i.version, &i.channel, &i.source];
        f.extend(i.files.iter().map(String::as_str));
        s += &f.join("\t");
        s.push('\n');
    }
    let tmp = path(&format!("{BROKEN}.tmp"));
    fs::write(&tmp, s)?;
    fs::rename(tmp, path(BROKEN))?;
    Ok(())
}

fn path(p: &str) -> PathBuf { Path::new(ROOT).join(p) }

fn load<T: DeserializeOwned + Default>(p: &str) -> Res<T> {
    match fs::read(path(p)) {
        Ok(b) => Ok(serde_json::from_slice(&b)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(e.into()),
    }
}
fn save<T: Serialize>(p: &str, v: &T) -> Res<()> {
    let tmp = path(&format!("{p}.tmp"));
    fs::write(&tmp, serde_json::to_vec_pretty(v)?)?;
    fs::rename(tmp, path(p))?;
    Ok(())
}

fn get(url: &str) -> Res<Vec<u8>> {
    let agent = ureq::AgentBuilder::new().https_only(true)
        .timeout_connect(std::time::Duration::from_secs(15)).build();
    let mut buf = Vec::new();
    agent.get(url).call()?.into_reader().read_to_end(&mut buf)?;
    Ok(buf)
}

fn mirrors() -> Res<Vec<String>> {
    let s = fs::read_to_string(path("etc/bin/mirrors.txt")).unwrap_or_default();
    let m: Vec<String> = s.lines().map(|l| l.trim().trim_end_matches('/').to_string())
        .filter(|l| !l.is_empty() && !l.starts_with('#')).collect();
    if m.is_empty() { return Err(format!("no mirrors, add one per line to {ROOT}/etc/bin/mirrors.txt").into()); }
    Ok(m)
}

fn fetch(mirror: &str, channel: &str) -> Res<Source> {
    let meta = serde_json::from_slice(&get(&format!("{mirror}/{channel}/meta.json"))?)?;
    Ok(Source { mirror: mirror.into(), channel: channel.into(), meta })
}

fn update() -> Res<()> {
    let mut all = Vec::new();
    for m in mirrors()? {
        for c in ["release", "debug"] {
            match fetch(&m, c) {
                Ok(s) => { println!("ok   {m}/{c}"); all.push(s) }
                Err(e) => eprintln!("fail {m}/{c}: {e}"),
            }
        }
    }
    if all.is_empty() { return Err("every mirror failed, keeping old cache".into()); }
    save("etc/bin/cache.json", &all)
}

fn valid_name(n: &str) -> bool {
    !n.is_empty() && !n.starts_with('.') && n.chars().all(|c| c.is_ascii_alphanumeric() || "-_.+".contains(c))
}

/// Only bin/, share/ and etc/ are writable, and bin's own files are off limits.
fn safe(p: &Path) -> bool {
    p.components().all(|c| matches!(c, Component::Normal(_)))
        && ["bin", "share", "etc"].iter().any(|d| p.starts_with(d))
        && !p.starts_with("etc/bin") && p != Path::new("bin/bin")
}

/// True if any parent folder of p is a symlink on disk.
fn through_link(p: &Path) -> bool {
    p.ancestors().skip(1).filter(|a| !a.as_os_str().is_empty())
        .any(|a| fs::symlink_metadata(Path::new(ROOT).join(a)).map_or(false, |m| m.file_type().is_symlink()))
}

fn delete(files: &[String]) {
    for f in files {
        let p = Path::new(f);
        if safe(p) && !through_link(p) { let _ = fs::remove_file(path(f)); }
    }
}

/// Deletes the files that no other installed package owns.
fn delete_unowned(name: &str, files: &[String], db: &Db) {
    let mine: Vec<String> = files.iter()
        .filter(|f| !db.iter().any(|(o, i)| o != name && i.files.contains(f))).cloned().collect();
    delete(&mine);
}

fn entry_path<R: Read>(e: &tar::Entry<R>) -> Res<PathBuf> {
    Ok(e.path()?.components().filter(|c| *c != Component::CurDir).collect())
}

/// Checks the whole archive without writing anything, returns its file list.
fn check(name: &str, data: &[u8], db: &Db) -> Res<Vec<String>> {
    let mut files = Vec::new();
    let mut links = Vec::new();
    let mut ar = tar::Archive::new(flate2::read::GzDecoder::new(data));
    for entry in ar.entries()? {
        let e = entry?;
        let p = entry_path(&e)?;
        let kind = e.header().entry_type();
        if kind.is_dir() { continue; }
        if !safe(&p) { return Err(format!("unsafe path in package: {}", p.display()).into()); }
        if kind.is_symlink() {
            let t = e.link_name()?.ok_or("bad symlink")?;
            if !t.components().all(|c| matches!(c, Component::Normal(_))) {
                return Err("symlink must point inside its own folder".into());
            }
            links.push(p.clone());
        } else if !kind.is_file() {
            return Err("unsupported entry type in package".into());
        }
        let rel = p.to_str().ok_or("non UTF-8 path")?.to_string();
        if rel.chars().any(char::is_control) { return Err("control character in path".into()); }
        if let Some((o, _)) = db.iter().find(|(o, i)| *o != name && i.files.contains(&rel)) {
            return Err(format!("{rel} already belongs to {o}").into());
        }
        files.push(rel);
    }
    // nothing may go through a symlink, whether it's on disk or in this archive
    for f in &files {
        let p = Path::new(f);
        if through_link(p) || links.iter().any(|l| p != l && p.starts_with(l)) {
            return Err(format!("{f} goes through a symlink").into());
        }
    }
    Ok(files)
}

fn unpack(data: &[u8]) -> Res<()> {
    let mut ar = tar::Archive::new(flate2::read::GzDecoder::new(data));
    for entry in ar.entries()? {
        let mut e = entry?;
        if e.header().entry_type().is_dir() { continue; }
        let p = entry_path(&e)?;
        if through_link(&p) { return Err(format!("{} goes through a symlink", p.display()).into()); }
        let dest = Path::new(ROOT).join(&p);
        fs::create_dir_all(dest.parent().ok_or("bad path")?)?;
        let _ = fs::remove_file(&dest);
        e.unpack(&dest)?;
    }
    Ok(())
}

fn install(name: &str, data: &[u8], version: &str, channel: &str, source: &str) -> Res<()> {
    if !valid_name(name) { return Err("invalid package name".into()); }
    if source.chars().any(char::is_control) { return Err("control character in file path".into()); }
    let mut db: Db = load("etc/bin/installed.json")?;
    let files = check(name, data, &db)?;

    // record it as broken first, so a failure or a killed process leaves a trace
    let mut broken = load_broken()?;
    let mut tracked = files.clone();
    if let Some(prev) = broken.get(name) {
        tracked.extend(prev.files.iter().filter(|f| !files.contains(f)).cloned());
    }
    broken.insert(name.into(), Broken { version: version.into(), channel: channel.into(),
        source: source.into(), files: tracked.clone() });
    save_broken(&broken)?;

    unpack(data).map_err(|e| format!("{e}\n{name} is half installed, run bin --fix-broken or bin --remove-broken"))?;

    if let Some(old) = db.get(name) { tracked.extend(old.files.iter().cloned()); }
    let stale: Vec<String> = tracked.into_iter().filter(|f| !files.contains(f)).collect();
    delete_unowned(name, &stale, &db);
    db.insert(name.into(), Installed { version: version.into(), channel: channel.into(), files });
    save("etc/bin/installed.json", &db)?;
    broken.remove(name);
    save_broken(&broken)?;
    println!("installed {name} {version}");
    Ok(())
}

fn fix_broken() -> Res<i32> {
    let broken = load_broken()?;
    if broken.is_empty() { println!("nothing broken"); }
    let mut failed = 0;
    for (n, b) in &broken {
        let result = if b.channel == "local" {
            fs::read(&b.source).map_err(Into::into).and_then(|d| install(n, &d, &b.version, &b.channel, &b.source))
        } else {
            add_remote(n, &b.channel)
        };
        if let Err(e) = result { eprintln!("{n}: {e}"); failed = 1; }
    }
    Ok(failed)
}

/// Removes every half installed package, including an older version a failed upgrade left behind.
fn remove_broken() -> Res<()> {
    let mut broken = load_broken()?;
    if broken.is_empty() { println!("nothing broken"); return Ok(()); }
    let mut db: Db = load("etc/bin/installed.json")?;
    for (n, b) in std::mem::take(&mut broken) {
        let mut files = b.files;
        if let Some(old) = db.remove(&n) { files.extend(old.files); }
        delete_unowned(&n, &files, &db);
        println!("removed {n}");
    }
    save("etc/bin/installed.json", &db)?;
    save_broken(&broken)
}

fn add_remote(name: &str, channel: &str) -> Res<()> {
    for m in mirrors()? {
        let src = match fetch(&m, channel) {
            Ok(s) => s,
            Err(e) => { eprintln!("skip {m}: {e}"); continue }
        };
        let Some(pkg) = src.meta.packages.get(name) else { continue };
        if !valid_name(&pkg.file) { return Err("invalid file name in meta.json".into()); }
        let data = get(&format!("{m}/{channel}/{}", pkg.file))?;
        let hash: String = Sha256::digest(&data).iter().map(|b| format!("{b:02x}")).collect();
        if !hash.eq_ignore_ascii_case(&pkg.sha256) { return Err("sha256 mismatch".into()); }
        return install(name, &data, &pkg.version, channel, "");
    }
    Err(format!("{name} not found on any mirror ({channel})").into())
}

fn run() -> Res<i32> {
    let args: Vec<String> = env::args().skip(1).collect();
    let has = |f: &str| args.iter().any(|a| a == f);
    let (local, now, debug) = (has("-l"), has("-r"), has("-d"));
    let words: Vec<&str> = args.iter().map(String::as_str).filter(|a| !["-l", "-r", "-d"].contains(a)).collect();
    for d in ["bin", "share", "etc/bin"] { fs::create_dir_all(path(d))?; }

    match words.as_slice() {
        ["add", target] => {
            let name = if local {
                let n = Path::new(target).file_name().and_then(|n| n.to_str()).ok_or("bad file")?;
                let n = n.strip_suffix(".tar.gz").ok_or("local package must be .tar.gz")?;
                let source = fs::canonicalize(target)?;
                install(n, &fs::read(&source)?, "local", "local", source.to_str().ok_or("non UTF-8 path")?)?;
                n
            } else {
                add_remote(target, if debug { "debug" } else { "release" })?;
                target
            };
            if now {
                let status = Command::new(path("bin").join(name)).status()?;
                return Ok(status.code().unwrap_or(1));
            }
        }
        ["remove", name] => {
            let mut db: Db = load("etc/bin/installed.json")?;
            let mut broken = load_broken()?;
            let (old, half) = (db.remove(*name), broken.remove(*name));
            if old.is_none() && half.is_none() { return Err("not installed".into()); }
            let mut files = old.map(|i| i.files).unwrap_or_default();
            files.extend(half.map(|b| b.files).unwrap_or_default());
            delete_unowned(name, &files, &db);
            save("etc/bin/installed.json", &db)?;
            save_broken(&broken)?;
            println!("removed {name}");
        }
        ["list"] => {
            for (n, i) in load::<Db>("etc/bin/installed.json")? { println!("{n} {} [{}]", i.version, i.channel); }
        }
        ["show" | "search", q] => {
            let cache: Vec<Source> = load("etc/bin/cache.json")?;
            let channel = if debug { "debug" } else { "release" };
            let show = words[0] == "show";
            let needle = q.to_lowercase();
            let mut found = false;
            for s in cache.iter().filter(|s| s.channel == channel) {
                for (n, p) in &s.meta.packages {
                    if show && n == q {
                        println!("{n} {}\n{}\nmirror: {}\nfile: {}\nsha256: {}", p.version, p.desc, s.mirror, p.file, p.sha256);
                        return Ok(0);
                    }
                    if !show && format!("{n} {}", p.desc).to_lowercase().contains(&needle) {
                        println!("{n} {} - {}", p.version, p.desc);
                        found = true;
                    }
                }
            }
            if !found { return Err("nothing found (try bin update)".into()); }
        }
        ["update"] => update()?,
        ["--fix-broken"] => return fix_broken(),
        ["--remove-broken"] => remove_broken()?,
        ["upgrade", target] => {
            update()?;
            let cache: Vec<Source> = load("etc/bin/cache.json")?;
            let db: Db = load("etc/bin/installed.json")?;
            if *target != "all" && !db.contains_key(*target) { return Err("not installed".into()); }
            let mut failed = 0;
            for (n, i) in db.iter().filter(|(n, _)| *target == "all" || n == target) {
                let newest = cache.iter().filter(|s| s.channel == i.channel).find_map(|s| s.meta.packages.get(n));
                match newest {
                    Some(p) if p.version != i.version => {
                        if let Err(e) = add_remote(n, &i.channel) { eprintln!("{n}: {e}"); failed = 1; }
                    }
                    _ => println!("{n}: nothing to upgrade"),
                }
            }
            return Ok(failed);
        }
        _ => {
            eprintln!("usage: bin add [-d] [-l] [-r] <pkg|file> | remove <pkg> | show <pkg> | search <text> | list | update | upgrade <pkg|all> | --fix-broken | --remove-broken");
            return Ok(2);
        }
    }
    Ok(0)
}

fn main() {
    let code = run().unwrap_or_else(|e| { eprintln!("bin: {e}"); 1 });
    std::process::exit(code);
}
