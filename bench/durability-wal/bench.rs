//! Source-bound durability benchmark, not a general database comparison.
#[path = "src/resp_durable.rs"]
mod resp_durable;
use resp_durable::RowJournal;
use std::{
    collections::BTreeMap,
    ffi::{c_char, c_int, c_uchar, c_void, CStr, CString},
    fs,
    io::{self, BufRead, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    ptr,
    time::Instant,
};
#[link(name = "libsqlite3.so.0", kind = "dylib", modifiers = "+verbatim")]
unsafe extern "C" {
    fn sqlite3_libversion() -> *const c_char;
    fn sqlite3_open(filename: *const c_char, db: *mut *mut c_void) -> c_int;
    fn sqlite3_close(db: *mut c_void) -> c_int;
    fn sqlite3_errmsg(db: *mut c_void) -> *const c_char;
    fn sqlite3_exec(
        db: *mut c_void,
        sql: *const c_char,
        callback: Option<
            unsafe extern "C" fn(*mut c_void, c_int, *mut *mut c_char, *mut *mut c_char) -> c_int,
        >,
        arg: *mut c_void,
        errmsg: *mut *mut c_char,
    ) -> c_int;
    fn sqlite3_prepare_v2(
        db: *mut c_void,
        sql: *const c_char,
        n: c_int,
        stmt: *mut *mut c_void,
        tail: *mut *const c_char,
    ) -> c_int;
    fn sqlite3_bind_text(
        stmt: *mut c_void,
        index: c_int,
        value: *const c_char,
        n: c_int,
        dropper: Option<unsafe extern "C" fn(*mut c_void)>,
    ) -> c_int;
    fn sqlite3_bind_blob(
        stmt: *mut c_void,
        index: c_int,
        value: *const c_void,
        n: c_int,
        dropper: Option<unsafe extern "C" fn(*mut c_void)>,
    ) -> c_int;
    fn sqlite3_step(stmt: *mut c_void) -> c_int;
    fn sqlite3_reset(stmt: *mut c_void) -> c_int;
    fn sqlite3_clear_bindings(stmt: *mut c_void) -> c_int;
    fn sqlite3_finalize(stmt: *mut c_void) -> c_int;
    fn sqlite3_column_text(stmt: *mut c_void, i: c_int) -> *const c_uchar;
    fn sqlite3_column_blob(stmt: *mut c_void, i: c_int) -> *const c_void;
    fn sqlite3_column_bytes(stmt: *mut c_void, i: c_int) -> c_int;
}
struct Db(*mut c_void);
impl Db {
    fn open(path: &Path, initialize: bool) -> Self {
        let path = CString::new(path.to_str().unwrap()).unwrap();
        let mut p = ptr::null_mut();
        unsafe { assert_eq!(sqlite3_open(path.as_ptr(), &mut p), 0) };
        let db = Self(p);
        if initialize {
            db.exec("PRAGMA journal_mode=WAL");
        }
        db.exec("PRAGMA synchronous=FULL");
        db.exec("PRAGMA wal_autocheckpoint=0");
        if initialize {
            db.exec("CREATE TABLE kv(k TEXT PRIMARY KEY,v BLOB NOT NULL) WITHOUT ROWID");
        }
        assert_eq!(db.scalar("PRAGMA journal_mode"), "wal");
        assert_eq!(db.scalar("PRAGMA synchronous"), "2");
        db
    }
    fn check(&self, c: c_int) {
        if c != 0 {
            panic!("SQLite {} {}", c, unsafe {
                CStr::from_ptr(sqlite3_errmsg(self.0)).to_string_lossy()
            })
        }
    }
    fn exec(&self, sql: &str) {
        let s = CString::new(sql).unwrap();
        self.check(unsafe {
            sqlite3_exec(self.0, s.as_ptr(), None, ptr::null_mut(), ptr::null_mut())
        })
    }
    fn prepare(&self, sql: &str) -> Stmt {
        let s = CString::new(sql).unwrap();
        let mut stmt = ptr::null_mut();
        self.check(unsafe {
            sqlite3_prepare_v2(self.0, s.as_ptr(), -1, &mut stmt, ptr::null_mut())
        });
        Stmt(stmt)
    }
    fn scalar(&self, sql: &str) -> String {
        let s = self.prepare(sql);
        unsafe {
            assert_eq!(sqlite3_step(s.0), 100);
            CStr::from_ptr(sqlite3_column_text(s.0, 0).cast())
                .to_string_lossy()
                .to_string()
        }
    }
}
impl Drop for Db {
    fn drop(&mut self) {
        unsafe { assert_eq!(sqlite3_close(self.0), 0) }
    }
}
struct Stmt(*mut c_void);
impl Stmt {
    fn mutate(&mut self, key: &str, value: Option<&[u8]>) {
        unsafe {
            assert_eq!(
                sqlite3_bind_text(self.0, 1, key.as_ptr().cast(), key.len() as i32, None),
                0
            );
            if let Some(v) = value {
                assert_eq!(
                    sqlite3_bind_blob(self.0, 2, v.as_ptr().cast(), v.len() as i32, None),
                    0
                );
            }
            assert_eq!(sqlite3_step(self.0), 101);
            assert_eq!(sqlite3_reset(self.0), 0);
            assert_eq!(sqlite3_clear_bindings(self.0), 0);
        }
    }
}
impl Drop for Stmt {
    fn drop(&mut self) {
        unsafe { assert_eq!(sqlite3_finalize(self.0), 0) }
    }
}
fn op(i: usize, size: usize) -> (String, Option<Vec<u8>>) {
    let key = format!("k{:04}", (i * 17) % 257);
    let v = if i % 7 == 0 {
        None
    } else {
        Some(
            (0..size)
                .map(|j| ((i.wrapping_mul(131) ^ j.wrapping_mul(31) ^ (j >> 4)) % 251) as u8)
                .collect(),
        )
    };
    (key, v)
}
fn expected(n: usize, size: usize) -> BTreeMap<String, Vec<u8>> {
    let mut expected = BTreeMap::new();
    for i in 0..n {
        let (k, v) = op(i, size);
        match v {
            Some(v) => {
                expected.insert(k, v);
            }
            None => {
                expected.remove(&k);
            }
        }
    }
    expected
}
fn peak() -> u64 {
    fs::read_to_string("/proc/self/status")
        .unwrap()
        .lines()
        .find(|s| s.starts_with("VmHWM:"))
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap()
}
fn stats(mut nanos: Vec<u128>, initialized: u128) {
    let total: u128 = nanos.iter().sum();
    nanos.sort_unstable();
    let ix = |p: usize| nanos[(nanos.len() * p).div_ceil(100) - 1];
    println!(
        "RESULT {} {} {} {} {} {} {}",
        nanos.len(),
        total,
        ix(50),
        ix(95),
        ix(99),
        peak(),
        initialized
    );
}
fn write_iota(dir: &Path, n: usize, size: usize) {
    let t = Instant::now();
    let (mut j, r) = RowJournal::open(dir).unwrap();
    let init = t.elapsed().as_nanos();
    assert!(r.strings.is_empty());
    let mut times = vec![];
    for i in 0..n {
        let (k, v) = op(i, size);
        let t = Instant::now();
        match v {
            Some(v) => j.put(&k, &v, None).unwrap(),
            None => j.del(&k).unwrap(),
        };
        times.push(t.elapsed().as_nanos());
    }
    stats(times, init);
    io::stdout().flush().unwrap();
    let _ = io::stdin().lock().lines().next();
    std::hint::black_box(j);
}
fn write_sqlite(dir: &Path, n: usize, size: usize) {
    let t = Instant::now();
    let db = Db::open(&dir.join("db.sqlite"), true);
    let mut put =
        db.prepare("INSERT INTO kv(k,v) VALUES(?1,?2) ON CONFLICT(k) DO UPDATE SET v=excluded.v");
    let mut del = db.prepare("DELETE FROM kv WHERE k=?1");
    let init = t.elapsed().as_nanos();
    let mut times = vec![];
    for i in 0..n {
        let (k, v) = op(i, size);
        let t = Instant::now();
        match &v {
            Some(v) => put.mutate(&k, Some(v)),
            None => del.mutate(&k, None),
        };
        times.push(t.elapsed().as_nanos());
    }
    stats(times, init);
    io::stdout().flush().unwrap();
    let _ = io::stdin().lock().lines().next();
    std::hint::black_box((&db, &put, &del));
}
fn read_iota(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    let (_j, r) = RowJournal::open(dir).unwrap();
    assert!(r.hashes.is_empty() && r.lists.is_empty() && r.zsets.is_empty());
    r.strings
        .into_iter()
        .map(|(k, v, e)| {
            assert_eq!(e, None);
            (k, v)
        })
        .collect()
}
fn read_sqlite(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    let db = Db::open(&dir.join("db.sqlite"), false);
    let s = db.prepare("SELECT k,v FROM kv ORDER BY k");
    let mut rows = BTreeMap::new();
    unsafe {
        loop {
            let rc = sqlite3_step(s.0);
            if rc == 101 {
                break;
            }
            assert_eq!(rc, 100);
            let k = CStr::from_ptr(sqlite3_column_text(s.0, 0).cast())
                .to_string_lossy()
                .to_string();
            let n = sqlite3_column_bytes(s.0, 1) as usize;
            let v =
                std::slice::from_raw_parts(sqlite3_column_blob(s.0, 1).cast::<u8>(), n).to_vec();
            assert!(rows.insert(k, v).is_none());
        }
    }
    rows
}
fn bytes(dir: &Path) -> u64 {
    fs::read_dir(dir)
        .unwrap()
        .map(|x| x.unwrap().metadata().unwrap().len())
        .sum()
}
fn main() {
    let args = std::env::args().collect::<Vec<_>>();
    if args.len() >= 5 {
        let mode = &args[1];
        let dir = PathBuf::from(&args[2]);
        let n = args[3].parse().unwrap();
        let size = args[4].parse().unwrap();
        match mode.as_str() {
            "write-iota" => write_iota(&dir, n, size),
            "write-sqlite" => write_sqlite(&dir, n, size),
            "read-iota" | "read-sqlite" => {
                let t = Instant::now();
                let actual = if mode == "read-iota" {
                    read_iota(&dir)
                } else {
                    read_sqlite(&dir)
                };
                let ns = t.elapsed().as_nanos();
                let oracle = expected(n, size);
                assert_eq!(actual, oracle);
                println!(
                    "EXACT {} {} {} {}",
                    actual.len(),
                    actual.values().map(Vec::len).sum::<usize>(),
                    ns,
                    peak()
                );
            }
            _ => panic!("unknown mode"),
        }
        return;
    }
    let exe = std::env::current_exe().unwrap();
    let base = PathBuf::from(args.get(1).expect("dedicated existing scratch data dir"));
    assert!(base.is_dir());
    let n = 2200usize;
    println!("sqlite_version,{}", unsafe {
        CStr::from_ptr(sqlite3_libversion()).to_string_lossy()
    });
    println!("engine,round,payload_bytes,acknowledged,op_ns_total,p50_ns,p95_ns,p99_ns,write_peak_rss_kib,init_ns,bytes_after_kill,restart_live_rows,restart_live_value_bytes,restart_ns,restart_peak_rss_kib,bytes_after_reopen");
    for size in [64, 4096] {
        for round in 0..3 {
            let order = if round % 2 == 0 {
                ["iota", "sqlite"]
            } else {
                ["sqlite", "iota"]
            };
            for engine in order {
                let d = base.join(format!("{engine}-{size}-{round}"));
                fs::create_dir(&d).unwrap();
                let mut child = Command::new(&exe)
                    .arg(format!("write-{engine}"))
                    .arg(&d)
                    .arg(n.to_string())
                    .arg(size.to_string())
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .spawn()
                    .unwrap();
                let mut line = String::new();
                let mut buf = io::BufReader::new(child.stdout.take().unwrap());
                buf.read_line(&mut line).unwrap();
                assert!(line.starts_with("RESULT "), "{line}");
                child.kill().unwrap();
                let status = child.wait().unwrap();
                assert!(!status.success());
                let b = bytes(&d);
                let result = Command::new(&exe)
                    .arg(format!("read-{engine}"))
                    .arg(&d)
                    .arg(n.to_string())
                    .arg(size.to_string())
                    .output()
                    .unwrap();
                assert!(
                    result.status.success(),
                    "{}",
                    String::from_utf8_lossy(&result.stderr)
                );
                let exact = String::from_utf8(result.stdout).unwrap();
                assert!(exact.starts_with("EXACT "));
                println!(
                    "{engine},{round},{size},{},{b},{},{}",
                    line.trim()
                        .strip_prefix("RESULT ")
                        .unwrap()
                        .replace(' ', ","),
                    exact
                        .trim()
                        .strip_prefix("EXACT ")
                        .unwrap()
                        .replace(' ', ","),
                    bytes(&d)
                );
                fs::remove_dir_all(d).unwrap();
            }
        }
    }
}
