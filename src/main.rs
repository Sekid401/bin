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

fn delete(files: &[String]) {
    for f in files { let _ = fs::remove_file(path(f)); }
}

fn extract(name: &str, data: &[u8], db: &Db) -> Res<Vec<String>> {
    // pass 1 validates everything, pass 2 writes
    let mut files = Vec::new();
    for write in [false, true] {
        let mut ar = tar::Archive::new(flate2::read::GzDecoder::new(data));
        for entry in ar.entries()? {
            let mut e = entry?;
            let p: PathBuf = e.path()?.components().filter(|c| *c != Component::CurDir).collect();
            let kind = e.header().entry_type();
            if kind.is_dir() { continue; }
            if !safe(&p) { return Err(format!("unsafe path in package: {}", p.display()).into()); }
            if kind.is_symlink() {
                let t = e.link_name()?.ok_or("bad symlink")?;
                if !t.components().all(|c| matches!(c, Component::Normal(_))) {
                    return Err("symlink must point inside its own folder".into());
                }
            } else if !kind.is_file() {
                return Err("unsupported entry type in package".into());
            }
            let rel = p.to_str().ok_or("non UTF-8 path")?.to_string();
            if write {
                let dest = path(&rel);
                fs::create_dir_all(dest.parent().ok_or("bad path")?)?;
                let _ = fs::remove_file(&dest);
                e.unpack(&dest)?;
            } else {
                if let Some((o, _)) = db.iter().find(|(o, i)| *o != name && i.files.contains(&rel)) {
                    return Err(format!("{rel} already belongs to {o}").into());
                }
                files.push(rel);
            }
        }
    }
    Ok(files)
}

fn install(name: &str, data: &[u8], version: &str, channel: &str) -> Res<()> {
    if !valid_name(name) { return Err("invalid package name".into()); }
    let mut db: Db = load("etc/bin/installed.json")?;
    let files = extract(name, data, &db)?;
    if let Some(old) = db.get(name) {
        let stale: Vec<String> = old.files.iter().filter(|f| !files.contains(f)).cloned().collect();
        delete(&stale);
    }
    db.insert(name.into(), Installed { version: version.into(), channel: channel.into(), files });
    save("etc/bin/installed.json", &db)?;
    println!("installed {name} {version}");
    Ok(())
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
        return install(name, &data, &pkg.version, channel);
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
                install(n, &fs::read(target)?, "local", "local")?;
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
            delete(&db.remove(*name).ok_or("not installed")?.files);
            save("etc/bin/installed.json", &db)?;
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
            eprintln!("usage: bin add [-d] [-l] [-r] <pkg|file> | remove <pkg> | show <pkg> | search <text> | list | update | upgrade <pkg|all>");
            return Ok(2);
        }
    }
    Ok(0)
}

fn main() {
    let code = run().unwrap_or_else(|e| { eprintln!("bin: {e}"); 1 });
    std::process::exit(code);
}
