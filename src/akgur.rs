// akgur: каталог пакетов .akg. Формат и правила: SPEC.md в репозитории lev73748/akgur.
//
// Индекс (index.json) скачивает `akg update`. Пакеты ставятся тем же конвейером, что и .deb:
// Entry -> загрузка -> Pkg -> распаковка -> транзакция. Запись akgur в Entry:
//   uri      = "akgur:<ссылка на файл .akg>"
//   filename = локальное имя файла в кэше
// Хеш sha256 и размер берутся из индекса и проверяются при загрузке всегда,
// кроме явного --skip-hash (с подтверждением "yes" в терминале).

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Mutex, OnceLock};

use sha2::{Digest, Sha256};

use crate::db::Control;
use crate::deb::{akg_symlink_ok, norm_name, open_akg, valid_pkg_name, Pkg, AKG_DIRS};
use crate::net;
use crate::repo::{self, parse_entry, Entry};
use crate::util::*;

const DEFAULT_URL: &str = "https://raw.githubusercontent.com/lev73748/akgur/index/index.json";
const MARK: &str = "akgur:";
const MAX_INDEX: u64 = 32 * 1024 * 1024;
const MAX_ARCHIVE: u64 = 200 * 1024 * 1024;
const MAX_UNPACKED: u64 = 1024 * 1024 * 1024;
const MAX_MEMBERS: usize = 100_000;
const MAX_SCRIPT: u64 = 256 * 1024;
const TRIGGERS: [&str; 4] = ["preinst", "postinst", "prerm", "postrm"];

/// --skip-hash: не сверять sha256 и размер файлов akgur (после подтверждения).
pub static SKIP_HASH: AtomicBool = AtomicBool::new(false);

static FORCED: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

/// Пакет, который надо взять из akgur (akgur/<имя> или выбор "2" при конфликте имён).
pub fn force(name: &str) {
    FORCED
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(name.to_string());
}

pub fn forced() -> HashSet<String> {
    FORCED
        .get()
        .map(|m| m.lock().unwrap_or_else(|e| e.into_inner()).clone())
        .unwrap_or_default()
}

pub fn is_akgur(e: &Entry) -> bool {
    e.uri.starts_with(MARK)
}

pub fn url_of(e: &Entry) -> String {
    e.uri.strip_prefix(MARK).unwrap_or("").to_string()
}

/// Короткое имя репозитория для search / list: termux-main, tur.kcubeterm.com, akgur.
pub fn source_label(e: &Entry) -> String {
    if is_akgur(e) {
        return "akgur".to_string();
    }
    let t = e.uri.trim_end_matches('/');
    let t = t
        .strip_prefix("https://")
        .or_else(|| t.strip_prefix("http://"))
        .unwrap_or(t);
    match t.split_once('/') {
        Some((_, path)) => path
            .rsplit('/')
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or(t)
            .to_string(),
        None => t.to_string(),
    }
}

fn enabled() -> bool {
    std::env::var_os("AKG_NO_AKGUR").is_none() && !repo::is_custom()
}

fn index_url() -> String {
    match std::env::var("AKG_AKGUR_URL") {
        Ok(u) if u.starts_with("https://") => u,
        _ => DEFAULT_URL.to_string(),
    }
}

fn state_path(prefix: &Path) -> PathBuf {
    prefix.join("var/lib/akg/akgur")
}

// ------------------------------------------------------------ index

pub struct Loaded {
    pub pkgs: HashMap<String, Entry>,
    pub yanked: HashSet<String>,
}

fn valid_version(v: &str) -> bool {
    !v.is_empty()
        && v.len() <= 64
        && v.as_bytes()[0].is_ascii_digit()
        && v
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '+' | '~' | ':' | '-'))
}

fn valid_sha(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn valid_url(u: &str) -> bool {
    u.len() < 600
        && u.starts_with("https://github.com/")
        && u.contains("/releases/download/")
        && !u.chars().any(|c| c.is_whitespace() || c.is_control())
}

fn valid_arch(a: &str) -> bool {
    a == "all" || matches!(norm_arch(a).as_str(), "aarch64" | "arm" | "x86_64" | "i686")
}

/// Разбор index.json: только записи для этой архитектуры (или "all"), всё проверяется.
pub fn parse_index(data: &[u8], arch: &str) -> R<Loaded> {
    let v: serde_json::Value =
        serde_json::from_slice(data).map_err(|e| format!("akgur index: {e}"))?;
    if v.get("version").and_then(|x| x.as_u64()) != Some(1) {
        return Err("akgur index: unsupported format version".into());
    }
    let pk = v
        .get("packages")
        .and_then(|x| x.as_object())
        .ok_or("akgur index: no packages")?;
    let mut pkgs: HashMap<String, Entry> = HashMap::new();
    let mut yanked: HashSet<String> = HashSet::new();

    for (name, p) in pk {
        let Some(p) = p.as_object() else { continue };
        if !valid_pkg_name(name) {
            continue;
        }
        let version = p.get("version").and_then(|x| x.as_str()).unwrap_or("");
        if !valid_version(version) {
            continue;
        }
        if p.get("yanked").and_then(|x| x.as_bool()).unwrap_or(false) {
            yanked.insert(name.clone());
            continue;
        }
        let desc = p
            .get("description")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .replace(|c: char| c == '\n' || c == '\r', " ");
        let mut deps: Vec<String> = Vec::new();
        if let Some(a) = p.get("depends").and_then(|x| x.as_array()) {
            for d in a {
                if let Some(s) = d.as_str() {
                    let s = s.trim();
                    if !s.is_empty() && !s.contains(',') && !s.contains('\n') {
                        deps.push(s.to_string());
                    }
                }
            }
        }
        // архитектура: точное совпадение лучше "all"
        let Some(tables) = p.get("arch").and_then(|x| x.as_object()) else { continue };
        let mut pick: Option<(&String, &serde_json::Value)> = None;
        for (k, t) in tables {
            if !valid_arch(k) {
                continue;
            }
            if k != "all" && norm_arch(k) == arch {
                pick = Some((k, t));
                break;
            }
            if k == "all" && pick.is_none() {
                pick = Some((k, t));
            }
        }
        let Some((tarch, t)) = pick else { continue };
        let url = t.get("url").and_then(|x| x.as_str()).unwrap_or("");
        let sha = t.get("sha256").and_then(|x| x.as_str()).unwrap_or("");
        let size = t.get("size").and_then(|x| x.as_u64()).unwrap_or(0);
        if !valid_url(url) || !valid_sha(sha) || size == 0 || size > MAX_ARCHIVE {
            continue;
        }
        let fname = format!("{}_{}_{}.akg", name, version.replace(':', "_"), tarch);
        let mut st = format!(
            "Package: {name}\nVersion: {version}\nArchitecture: {tarch}\n"
        );
        if !deps.is_empty() {
            st.push_str(&format!("Depends: {}\n", deps.join(", ")));
        }
        st.push_str(&format!(
            "Description: {desc}\nFilename: {fname}\nSize: {size}\nSHA256: {sha}\n"
        ));
        let Some(mut e) = parse_entry(&st) else { continue };
        e.uri = format!("{MARK}{url}");
        pkgs.insert(name.clone(), e);
    }
    Ok(Loaded { pkgs, yanked })
}

/// Загрузить сохранённый индекс. None: akgur выключен или индекса нет.
pub fn load(prefix: &Path, arch: &str) -> Option<Loaded> {
    if !enabled() {
        return None;
    }
    let data = fs::read(state_path(prefix).join("index.json")).ok()?;
    match parse_index(&data, arch) {
        Ok(l) => Some(l),
        Err(e) => {
            eprintln!("{} {e}", paint("33", "warning:"));
            None
        }
    }
}

/// `akg update`: скачать индекс (условный запрос по ETag).
pub fn update(prefix: &Path) -> R<()> {
    if !enabled() {
        return Ok(());
    }
    let url = index_url();
    let dir = state_path(prefix);
    fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let ip = dir.join("index.json");
    let ep = dir.join("index.etag");
    let etag = if ip.exists() {
        fs::read_to_string(&ep)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    } else {
        None
    };
    match net::fetch_conditional(&url, etag.as_deref(), MAX_INDEX)? {
        None => eprintln!("  {} akgur (not modified)", paint("32", "ok")),
        Some((data, new_etag)) => {
            // битый индекс на диск не пишем
            let l = parse_index(&data, &arch())?;
            write_atomic(&ip, &data)?;
            match new_etag {
                Some(t) => write_atomic(&ep, t.as_bytes())?,
                None => {
                    let _ = fs::remove_file(&ep);
                }
            }
            eprintln!(
                "  {} akgur ({} packages for this device)",
                paint("32", "ok"),
                l.pkgs.len()
            );
        }
    }
    Ok(())
}

/// Если индекса akgur ещё нет, скачать его (ошибка — только предупреждение).
pub fn ensure(prefix: &Path) {
    if !enabled() || state_path(prefix).join("index.json").exists() {
        return;
    }
    if let Err(e) = update(prefix) {
        eprintln!("{} akgur: {e}", paint("33", "warning:"));
    }
}

/// Подмешать akgur в индекс: пакеты, которых нет в Termux, и явно выбранные (forced).
pub fn merge(idx: &mut repo::Index, ak: &Loaded, forced: &HashSet<String>) {
    for (name, e) in &ak.pkgs {
        if forced.contains(name) || !idx.by_name.contains_key(name) {
            idx.by_name.insert(name.clone(), vec![e.clone()]);
        }
    }
}

// ------------------------------------------------------------ вопросы пользователю

fn read_line() -> Option<String> {
    let mut l = String::new();
    match io::stdin().read_line(&mut l) {
        Ok(0) | Err(_) => None,
        Ok(_) => Some(l.trim().to_string()),
    }
}

/// Пакет есть и в Termux, и в akgur. true: взять akgur.
pub fn choose_source(name: &str, t: &Entry, a: &Entry, yes: bool) -> bool {
    let tl = source_label(t);
    if yes {
        eprintln!(
            "{} {name} is in {tl} and in akgur: using {tl} (akg install akgur/{name} takes akgur)",
            paint("33", "akg:")
        );
        return false;
    }
    eprintln!("{name} is available in several repositories:");
    eprintln!("  1) {:<16} {}", tl, t.vstr);
    eprintln!("  2) {:<16} {}", "akgur", a.vstr);
    for _ in 0..5 {
        eprint!("Choose [1-2] (default 1): ");
        match read_line() {
            None => return false,
            Some(s) if s.is_empty() || s == "1" => return false,
            Some(s) if s == "2" => return true,
            Some(_) => {}
        }
    }
    false
}

/// --skip-hash: громкое предупреждение и подтверждение словом "yes" в терминале.
pub fn confirm_skip_hash(names: &[String]) -> bool {
    eprintln!(
        "{} --skip-hash turns the integrity check OFF for: {}",
        paint("1;31", "WARNING:"),
        names.join(", ")
    );
    eprintln!("The files are NOT compared with the hash that was reviewed in akgur.");
    eprintln!("A replaced or malicious file would be installed and its scripts would run.");
    if unsafe { libc::isatty(0) } == 0 {
        eprintln!("--skip-hash needs an interactive terminal (-y does not confirm it)");
        return false;
    }
    eprint!("Type 'yes' to continue: ");
    read_line().map_or(false, |s| s == "yes")
}

/// Запуск скриптов из пакетов akgur: спрашиваем (по умолчанию нет).
pub fn confirm_scripts() -> bool {
    eprint!("Run them? [y/N] ");
    read_line().map_or(false, |s| {
        let s = s.to_lowercase();
        s == "y" || s == "yes"
    })
}

/// Какие скрипты (preinst, postinst, ...) есть в пакете akgur. Для deb-пакетов пусто.
pub fn script_list(p: &Pkg) -> Vec<String> {
    if p.ctrl.get("Akg-Source") != Some("akgur") {
        return Vec::new();
    }
    TRIGGERS
        .iter()
        .filter(|t| p.files.contains_key(**t))
        .map(|t| t.to_string())
        .collect()
}

// ------------------------------------------------------------ чтение .akg

fn is_sh_shebang(line: &str) -> bool {
    let l = line.trim();
    if !l.starts_with("#!") {
        return false;
    }
    let last = l[2..].split_whitespace().last().unwrap_or("");
    matches!(last.rsplit('/').next().unwrap_or(""), "sh" | "bash" | "dash" | "ash")
}

/// Собрать скрипт триггера из кусков: встроенный из Akg.toml и файлы scripts/*.<триггер>.
/// Один кусок остаётся как есть, несколько склеиваются (все должны быть sh).
fn combine(trig: &str, pieces: &[(String, String)], prefix: &str) -> R<String> {
    if pieces.len() == 1 {
        let b = &pieces[0].1;
        return Ok(if b.starts_with("#!") {
            b.clone()
        } else {
            format!("#!{prefix}/bin/sh\n{b}")
        });
    }
    let mut out = format!(
        "#!{prefix}/bin/sh\n# generated by akg from {} pieces\n",
        pieces.len()
    );
    for (label, body) in pieces {
        let first = body.lines().next().unwrap_or("");
        let text = if first.starts_with("#!") {
            if !is_sh_shebang(first) {
                return Err(format!(
                    "{trig}: {label} uses a non-sh interpreter and cannot be combined with other {trig} scripts"
                ));
            }
            body.lines().skip(1).collect::<Vec<_>>().join("\n")
        } else {
            body.to_string()
        };
        out.push_str(&format!("# --- {label}\n(\n{text}\n) || exit $?\n"));
    }
    Ok(out)
}

const AKG_KEYS: [&str; 7] = [
    "name",
    "version",
    "arch",
    "description",
    "depends",
    "conffiles",
    "triggers",
];

fn need_str(t: &toml::Table, k: &str) -> R<String> {
    t.get(k)
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| format!("Akg.toml: '{k}' is missing or not a string"))
}

/// Прочитать .akg: Akg.toml и скрипты. Файлы пакета здесь не распаковываются.
pub fn prepare(path: &Path) -> R<Pkg> {
    let bad = |x: &dyn std::fmt::Display| {
        format!("{}: not a valid .akg (tar + zstd expected): {x}", path.display())
    };
    let rd = open_akg(path)?;
    let mut ar = tar::Archive::new(rd);
    let mut meta: Option<Vec<u8>> = None;
    let mut scripts: Vec<(String, String)> = Vec::new();
    let mut count = 0usize;
    let mut total = 0u64;

    let entries = ar.entries().map_err(|x| bad(&x))?;
    for e in entries {
        let mut e = e.map_err(|x| bad(&x))?;
        count += 1;
        if count > MAX_MEMBERS {
            return Err(format!("{}: too many entries in the archive", path.display()));
        }
        let size = e.header().size().unwrap_or(0);
        total = total.saturating_add(size);
        if total > MAX_UNPACKED {
            return Err(format!("{}: unpacked size is above 1 GiB", path.display()));
        }
        let raw = e
            .path()
            .map_err(|x| bad(&x))?
            .to_string_lossy()
            .into_owned();
        let rel = norm_name(&raw).map_err(|x| format!("{}: {x}", path.display()))?;
        let is_file = e.header().entry_type().is_file();

        if rel == "/Akg.toml" {
            if !is_file || size > 65536 {
                return Err("Akg.toml must be a regular file under 64 KiB".to_string());
            }
            let mut b = Vec::new();
            e.read_to_end(&mut b).map_err(|x| bad(&x))?;
            meta = Some(b);
        } else if let Some(f) = rel.strip_prefix("/scripts/") {
            if !is_file {
                continue;
            }
            if f.contains('/') {
                return Err(format!("scripts/{f}: nested directories are not allowed"));
            }
            let ext = match f.rsplit_once('.') {
                Some((_, x)) => x,
                None => "",
            };
            if !TRIGGERS.contains(&ext) {
                return Err(format!(
                    "scripts/{f}: the extension must be one of {}",
                    TRIGGERS.join(", ")
                ));
            }
            if size > MAX_SCRIPT {
                return Err(format!("scripts/{f}: script is larger than 256 KiB"));
            }
            let mut b = Vec::new();
            e.read_to_end(&mut b).map_err(|x| bad(&x))?;
            let body =
                String::from_utf8(b).map_err(|_| format!("scripts/{f}: not valid UTF-8"))?;
            scripts.push((f.to_string(), body));
        }
    }

    let meta = meta.ok_or("Akg.toml is missing at the root of the archive")?;
    let text = String::from_utf8(meta).map_err(|_| "Akg.toml is not valid UTF-8".to_string())?;
    let t = text
        .parse::<toml::Table>()
        .map_err(|e| format!("Akg.toml: {e}"))?;
    for k in t.keys() {
        if !AKG_KEYS.contains(&k.as_str()) {
            return Err(format!("Akg.toml: unknown key '{k}'"));
        }
    }
    let name = need_str(&t, "name")?;
    let version = need_str(&t, "version")?;
    let arch = need_str(&t, "arch")?;
    if !valid_pkg_name(&name) {
        return Err(format!("Akg.toml: unsafe package name '{name}'"));
    }
    if !valid_version(&version) {
        return Err(format!("Akg.toml: bad version '{version}'"));
    }
    if !valid_arch(&arch) {
        return Err(format!("Akg.toml: unknown arch '{arch}'"));
    }
    let desc = match t.get("description") {
        Some(v) => v
            .as_str()
            .ok_or("Akg.toml: description must be a string")?
            .replace(|c: char| c == '\n' || c == '\r', " "),
        None => "akgur package".to_string(),
    };

    let mut depends: Vec<String> = Vec::new();
    if let Some(v) = t.get("depends") {
        let a = v.as_array().ok_or("Akg.toml: depends must be a list")?;
        for x in a {
            let s = x
                .as_str()
                .ok_or("Akg.toml: depends must be a list of strings")?
                .trim();
            if s.is_empty() || s.contains(',') || s.contains('\n') {
                return Err(format!("Akg.toml: bad dependency '{s}'"));
            }
            depends.push(s.to_string());
        }
    }

    let pre = prefix().to_string_lossy().into_owned();
    let pre = pre.trim_end_matches('/').to_string();

    let mut conffiles: Vec<String> = Vec::new();
    if let Some(v) = t.get("conffiles") {
        let a = v.as_array().ok_or("Akg.toml: conffiles must be a list")?;
        for x in a {
            let s = x.as_str().ok_or("Akg.toml: conffiles must be strings")?;
            if s.is_empty() || s.starts_with('/') || s.split('/').any(|c| c == "..") {
                return Err(format!("Akg.toml: conffile '{s}' must be a relative path"));
            }
            conffiles.push(format!("{pre}/{s}"));
        }
    }

    let mut inline: HashMap<String, String> = HashMap::new();
    if let Some(v) = t.get("triggers") {
        let tr = v.as_table().ok_or("Akg.toml: [triggers] must be a table")?;
        for (k, v) in tr {
            if !TRIGGERS.contains(&k.as_str()) {
                return Err(format!("Akg.toml: unknown trigger '{k}'"));
            }
            let s = v
                .as_str()
                .ok_or_else(|| format!("Akg.toml: trigger '{k}' must be a string"))?;
            if s.len() as u64 > MAX_SCRIPT {
                return Err(format!("Akg.toml: trigger '{k}' is larger than 256 KiB"));
            }
            inline.insert(k.clone(), s.to_string());
        }
    }

    scripts.sort();
    let mut files: HashMap<String, Vec<u8>> = HashMap::new();
    for trig in TRIGGERS {
        let mut pieces: Vec<(String, String)> = Vec::new();
        if let Some(s) = inline.get(trig) {
            pieces.push(("Akg.toml".to_string(), s.clone()));
        }
        for (f, b) in &scripts {
            if f.ends_with(&format!(".{trig}")) {
                pieces.push((format!("scripts/{f}"), b.clone()));
            }
        }
        if !pieces.is_empty() {
            files.insert(trig.to_string(), combine(trig, &pieces, &pre)?.into_bytes());
        }
    }

    let mut fields: Vec<(String, String)> = vec![
        ("Package".to_string(), name.clone()),
        ("Version".to_string(), version.clone()),
        ("Architecture".to_string(), arch.clone()),
        ("Maintainer".to_string(), "akgur".to_string()),
    ];
    if !depends.is_empty() {
        fields.push(("Depends".to_string(), depends.join(", ")));
    }
    fields.push(("Description".to_string(), desc));
    fields.push(("Akg-Source".to_string(), "akgur".to_string()));

    Ok(Pkg {
        name,
        version,
        arch,
        path: path.to_path_buf(),
        ctrl: Control { fields },
        files,
        conffiles,
        replaces: HashSet::new(),
        akg: true,
    })
}

// ------------------------------------------------------------ akg pack

fn walk(root: &Path, cur: &Path, out: &mut Vec<(PathBuf, String)>) -> R<()> {
    let mut ents: Vec<fs::DirEntry> = fs::read_dir(cur)
        .map_err(|e| format!("{}: {e}", cur.display()))?
        .flatten()
        .collect();
    ents.sort_by_key(|e| e.file_name());
    for e in ents {
        let p = e.path();
        let rel = p
            .strip_prefix(root)
            .map_err(|x| x.to_string())?
            .to_string_lossy()
            .into_owned();
        if rel == "Akg.toml" {
            continue;
        }
        let top = rel.split('/').next().unwrap_or("");
        if top != "scripts" && !AKG_DIRS.contains(&top) {
            return Err(format!(
                "{rel}: not allowed at the package root (allowed: {} and scripts)",
                AKG_DIRS.join(", ")
            ));
        }
        let md = fs::symlink_metadata(&p).map_err(|x| format!("{rel}: {x}"))?;
        let ft = md.file_type();
        if ft.is_symlink() {
            let t = fs::read_link(&p).map_err(|x| format!("{rel}: {x}"))?;
            akg_symlink_ok(&format!("/{rel}"), &t.to_string_lossy())?;
            out.push((p, rel));
        } else if ft.is_dir() {
            out.push((p.clone(), rel));
            walk(root, &p, out)?;
        } else if ft.is_file() {
            if md.permissions().mode() & 0o6000 != 0 {
                return Err(format!("{rel}: setuid/setgid bits are not allowed"));
            }
            out.push((p, rel));
        } else {
            return Err(format!("{rel}: unsupported file type"));
        }
    }
    Ok(())
}

fn sha256_of(p: &Path) -> io::Result<(String, u64)> {
    let mut f = File::open(p)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 128 * 1024];
    let mut n = 0u64;
    loop {
        let k = f.read(&mut buf)?;
        if k == 0 {
            break;
        }
        n += k as u64;
        h.update(&buf[..k]);
    }
    Ok((hex(h.finalize().as_slice()), n))
}

/// `akg pack <dir> [-o file.akg]`: собрать .akg (tar + zstd 19) и напечатать кусок main.toml.
pub fn pack(dir: &Path, out: Option<&Path>) -> R<()> {
    let meta_p = dir.join("Akg.toml");
    let text = fs::read_to_string(&meta_p).map_err(|e| format!("{}: {e}", meta_p.display()))?;
    let t = text
        .parse::<toml::Table>()
        .map_err(|e| format!("Akg.toml: {e}"))?;
    let name = need_str(&t, "name")?;
    let arch = need_str(&t, "arch")?;
    if !valid_pkg_name(&name) || !valid_arch(&arch) {
        return Err("Akg.toml: bad name or arch".into());
    }
    let mut items: Vec<(PathBuf, String)> = Vec::new();
    walk(dir, dir, &mut items)?;

    let out_path = match out {
        Some(p) => p.to_path_buf(),
        None => PathBuf::from(format!("{name}-{arch}.akg")),
    };
    let file = File::create(&out_path).map_err(|e| format!("{}: {e}", out_path.display()))?;
    let mut enc = zstd::stream::write::Encoder::new(io::BufWriter::new(file), 19)
        .map_err(|e| e.to_string())?;
    {
        let mut b = tar::Builder::new(&mut enc);
        b.mode(tar::HeaderMode::Deterministic);
        b.follow_symlinks(false);
        b.append_path_with_name(&meta_p, "Akg.toml")
            .map_err(|e| format!("Akg.toml: {e}"))?;
        for (p, n) in &items {
            b.append_path_with_name(p, n)
                .map_err(|e| format!("{n}: {e}"))?;
        }
        b.finish().map_err(|e| e.to_string())?;
    }
    let mut w = enc.finish().map_err(|e| e.to_string())?;
    w.flush().map_err(|e| e.to_string())?;
    drop(w);

    // проверяем получившийся файл тем же кодом, которым его будет читать akg
    let pkg = prepare(&out_path)?;
    let (sha, size) = sha256_of(&out_path).map_err(|e| e.to_string())?;
    println!(
        "{} {} ({}, {} files)",
        paint("1;32", "packed"),
        out_path.display(),
        fmt_bytes(size as f64),
        items.len()
    );
    let trig: Vec<&str> = TRIGGERS
        .iter()
        .copied()
        .filter(|t| pkg.files.contains_key(*t))
        .collect();
    if !trig.is_empty() {
        println!("scripts: {}", trig.join(", "));
    }
    if size > MAX_ARCHIVE {
        eprintln!(
            "{} the file is larger than 200 MiB, akgur will not accept it",
            paint("33", "warning:")
        );
    }
    println!("\nAdd to akgur/{}/main.toml (use the real link of your release):\n", pkg.name);
    println!("[{arch}]");
    println!(
        "url    = \"https://github.com/<you>/<repo>/releases/download/<tag>/{}\"",
        out_path.file_name().and_then(|n| n.to_str()).unwrap_or("package.akg")
    );
    println!("sha256 = \"{sha}\"");
    println!("size   = {size}");
    Ok(())
}

// ------------------------------------------------------------ tests

#[cfg(test)]
mod tests {
    use super::*;

    const IDX: &str = r#"{
      "version": 1,
      "generated": "2026-11-29T00:00:00Z",
      "packages": {
        "mytool": {
          "version": "1.2.0",
          "description": "A tool",
          "depends": ["libc++", "openssl (>= 3.0)"],
          "yanked": false,
          "arch": {
            "aarch64": {
              "url": "https://github.com/u/r/releases/download/1.2.0/mytool-aarch64.akg",
              "sha256": "0000000000000000000000000000000000000000000000000000000000000000",
              "size": 1234
            }
          }
        },
        "old": {
          "version": "1.0",
          "description": "gone",
          "yanked": true,
          "arch": {}
        },
        "evil": {
          "version": "1.0",
          "description": "bad url",
          "arch": { "aarch64": { "url": "https://example.com/x.akg",
            "sha256": "0000000000000000000000000000000000000000000000000000000000000000",
            "size": 10 } }
        }
      }
    }"#;

    #[test]
    fn index_parsing() {
        let l = parse_index(IDX.as_bytes(), "aarch64").unwrap();
        assert_eq!(l.pkgs.len(), 1);
        assert!(l.yanked.contains("old"));
        let e = &l.pkgs["mytool"];
        assert!(is_akgur(e));
        assert_eq!(e.vstr, "1.2.0");
        assert_eq!(e.size, 1234);
        assert_eq!(e.depends.len(), 2);
        assert!(url_of(e).starts_with("https://github.com/u/r/releases/download/"));
        assert_eq!(e.filename, "mytool_1.2.0_aarch64.akg");
    }

    #[test]
    fn other_arch_is_skipped() {
        let l = parse_index(IDX.as_bytes(), "x86_64").unwrap();
        assert!(l.pkgs.is_empty());
    }

    #[test]
    fn validators() {
        assert!(valid_version("1.2.0-1"));
        assert!(valid_version("1:2.0"));
        assert!(!valid_version("v1"));
        assert!(!valid_version(""));
        assert!(valid_sha(&"a".repeat(64)));
        assert!(!valid_sha(&"A".repeat(64)));
        assert!(!valid_url("http://github.com/u/r/releases/download/1/x"));
        assert!(!valid_url("https://github.com/u/r/archive/x"));
    }

    #[test]
    fn single_script_is_kept() {
        let one = vec![("Akg.toml".to_string(), "echo hi".to_string())];
        let s = combine("postinst", &one, "/p").unwrap();
        assert!(s.starts_with("#!/p/bin/sh\n"));
        assert!(s.contains("echo hi"));
        let own = vec![("scripts/a.postinst".to_string(), "#!/p/bin/bash\nx".to_string())];
        assert!(combine("postinst", &own, "/p").unwrap().starts_with("#!/p/bin/bash"));
    }

    #[test]
    fn scripts_are_combined() {
        let two = vec![
            ("Akg.toml".to_string(), "echo a".to_string()),
            ("scripts/b.postinst".to_string(), "#!/p/bin/sh\necho b".to_string()),
        ];
        let s = combine("postinst", &two, "/p").unwrap();
        assert!(s.contains("echo a") && s.contains("echo b"));
        assert!(!s.contains("#!/p/bin/sh\necho b"));
        let py = vec![
            ("Akg.toml".to_string(), "echo a".to_string()),
            ("scripts/b.postinst".to_string(), "#!/p/bin/python\nprint(1)".to_string()),
        ];
        assert!(combine("postinst", &py, "/p").is_err());
    }
}
