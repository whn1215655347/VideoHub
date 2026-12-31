//! VideoHub — 自建局域网视频库 + Web 播放器（Rust 单二进制）
//!
//! 功能：目录扫描、HTTP Range 流式播放、字幕（srt/ass/vtt 转 WebVTT）、
//!       ffmpeg 缩略图封面、多设备播放进度记忆。

use std::{
    collections::{HashMap, HashSet},
    fs,
    net::{IpAddr, SocketAddr},
    path::{Path as FsPath, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use argon2::{
    password_hash::{rand_core::OsRng, PasswordHash, PasswordHasher, PasswordVerifier, SaltString},
    Argon2,
};
use axum::{
    body::Body,
    extract::{ConnectInfo, DefaultBodyLimit, Multipart, Path, Query, Request, State},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{delete, get, patch, post, put},
    Extension, Json, Router,
};
use rusqlite::types::Value as SqlValue;
use rusqlite::{params, Connection};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio_util::io::ReaderStream;

const INDEX_HTML: &str = include_str!("../assets/index.html");
const VERSION: &str = env!("CARGO_PKG_VERSION");

const VIDEO_EXTS: &[&str] = &[
    "mp4", "m4v", "mkv", "webm", "mov", "avi", "flv", "wmv", "ts", "m2ts", "mpg", "mpeg", "ogv",
    "3gp",
];
const SUB_EXTS: &[&str] = &["vtt", "srt", "ass", "ssa"];

// ───────────────────────────── 配置 ─────────────────────────────

#[derive(Clone, Debug)]
struct Config {
    media: Vec<PathBuf>,
    listen: String,
    data: PathBuf,
    ffmpeg: String,
    name: String,
    admin_pass: Option<String>,
    admin_pass_file: Option<PathBuf>,
    auto_disk: bool,
    allow_loop_disks: bool,
    https_port: Option<u16>,
    tls_cert: Option<PathBuf>,
    tls_key: Option<PathBuf>,
}

fn need(args: &[String], i: usize, flag: &str) -> Result<String, String> {
    args.get(i)
        .cloned()
        .ok_or_else(|| format!("{flag} 缺少参数值"))
}

fn print_help() {
    println!(
        "VideoHub {VERSION} — 局域网视频库 + Web 播放器\n\n\
        用法: videohub [选项]\n\n\
          --media <目录>      视频目录，可重复指定（默认 ./media）\n\
          --listen <地址>     监听地址（默认 0.0.0.0:8180）\n\
          --port <端口>       仅改端口（监听 0.0.0.0:<端口>）\n\
          --data <目录>       数据目录（SQLite、缩略图缓存，默认 ./data）\n\
          --ffmpeg <路径>     ffmpeg 可执行文件（默认 $PATH 下的 ffmpeg）\n\
          --name <标题>       站点标题（默认 VideoHub）\n\
          --admin-pass <密码> 启用后台管理（/#/admin）并设置管理密码；不提供则后台关闭（建议改用 --admin-pass-file 或环境变量，不暴露在命令行）
\
          --admin-pass-file <文件>  从文件（首行）读管密码，避免进程命令行泄露
\
          --https-port <端口> 同时启用 HTTPS 监听（自动生成/加载自签名证书）
\
          --tls-cert <pem>    HTTPS 证书链（默认 data/tls/cert.pem，首次自动生成）
\
          --tls-key <pem>     HTTPS 私钥（默认 data/tls/key.pem）
\
          --no-auto-disk      关闭「新硬盘自动识别/初始化/挂载」（默认开启）\n\
          --allow-loop-disks  允许将 loop 设备也视为新硬盘自动初始化（仅测试/模拟用）\n\
          --help, -h          显示帮助"
    );
}

impl Config {
    fn from_args() -> Result<Config, String> {
        let mut cfg = Config {
            media: Vec::new(),
            listen: "0.0.0.0:8180".into(),
            data: PathBuf::from("data"),
            ffmpeg: "ffmpeg".into(),
            name: "VideoHub".into(),
            admin_pass: None,
            admin_pass_file: None,
            auto_disk: true,
            allow_loop_disks: false,
            https_port: None,
            tls_cert: None,
            tls_key: None,
        };
        let args: Vec<String> = std::env::args().skip(1).collect();
        let mut i = 0;
        while i < args.len() {
            match args[i].as_str() {
                "--media" | "-m" => {
                    i += 1;
                    cfg.media.push(PathBuf::from(need(&args, i, "--media")?));
                }
                "--listen" | "-l" => {
                    i += 1;
                    cfg.listen = need(&args, i, "--listen")?;
                }
                "--port" => {
                    i += 1;
                    let p: u16 = need(&args, i, "--port")?
                        .parse()
                        .map_err(|_| "无效端口".to_string())?;
                    cfg.listen = format!("0.0.0.0:{p}");
                }
                "--data" => {
                    i += 1;
                    cfg.data = PathBuf::from(need(&args, i, "--data")?);
                }
                "--ffmpeg" => {
                    i += 1;
                    cfg.ffmpeg = need(&args, i, "--ffmpeg")?;
                }
                "--name" => {
                    i += 1;
                    cfg.name = need(&args, i, "--name")?;
                }
                "--admin-pass" => {
                    i += 1;
                    let p = need(&args, i, "--admin-pass")?;
                    if p.trim().is_empty() {
                        return Err("--admin-pass 不能为空".into());
                    }
                    cfg.admin_pass = Some(p);
                }
                "--admin-pass-file" => {
                    i += 1;
                    cfg.admin_pass_file = Some(PathBuf::from(need(&args, i, "--admin-pass-file")?));
                }
                "--https-port" => {
                    i += 1;
                    let p: u16 = need(&args, i, "--https-port")?
                        .parse()
                        .map_err(|_| "无效 HTTPS 端口".to_string())?;
                    cfg.https_port = Some(p);
                }
                "--tls-cert" => {
                    i += 1;
                    cfg.tls_cert = Some(PathBuf::from(need(&args, i, "--tls-cert")?));
                }
                "--tls-key" => {
                    i += 1;
                    cfg.tls_key = Some(PathBuf::from(need(&args, i, "--tls-key")?));
                }
                "--no-auto-disk" => {
                    cfg.auto_disk = false;
                }
                "--allow-loop-disks" => {
                    cfg.allow_loop_disks = true;
                }
                "--help" | "-h" => {
                    print_help();
                    std::process::exit(0);
                }
                other => return Err(format!("未知参数: {other}")),
            }
            i += 1;
        }
        if cfg.media.is_empty() {
            cfg.media.push(PathBuf::from("media"));
        }
        // 管理密码来源优先级：命令行 --admin-pass > --admin-pass-file > 环境变量 VIDEOHUB_ADMIN_PASS
        if cfg.admin_pass.is_none() {
            if let Some(f) = &cfg.admin_pass_file {
                match fs::read_to_string(f) {
                    Ok(s) => {
                        let p = s.lines().next().unwrap_or("").trim().to_string();
                        if !p.is_empty() {
                            cfg.admin_pass = Some(p);
                        }
                    }
                    Err(e) => return Err(format!("读取 --admin-pass-file 失败: {e}")),
                }
            }
        }
        if cfg.admin_pass.is_none() {
            if let Ok(p) = std::env::var("VIDEOHUB_ADMIN_PASS") {
                let p = p.trim().to_string();
                if !p.is_empty() {
                    cfg.admin_pass = Some(p);
                }
            }
        }
        Ok(cfg)
    }
}

// ───────────────────────────── 状态 ─────────────────────────────

struct Inner {
    cfg: Config,
    db: Mutex<Connection>,
    thumb_sem: tokio::sync::Semaphore,
    variant_sem: tokio::sync::Semaphore,
    scan_mu: Mutex<()>,
    ffmpeg_ok: bool,
    /// 探测到的可用视频编码器（libx264 / nvenc / qsv）
    encoders: Vec<String>,
    admin_pass: Option<String>,
    tickets: Mutex<HashMap<String, UploadTicket>>,
    login_guard: Mutex<HashMap<String, LoginGuard>>,
    captchas: Mutex<HashMap<String, CaptchaEntry>>,
    match_job: Mutex<MatchJob>,
    transcode_cancel: Mutex<HashMap<String, Arc<std::sync::atomic::AtomicBool>>>,
    maint_mu: Mutex<()>,
    /// 全局播放限速令牌桶（KB/s 限速时由所有限速流共享）
    rate: Mutex<RateBucket>,
}

/// 令牌桶状态：tokens 当前可用字节额度，last_ms 上次刷新时间（毫秒时间戳）
struct RateBucket {
    tokens: f64,
    last_ms: i64,
}

type AppState = Arc<Inner>;

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn open_db(path: &FsPath) -> rusqlite::Result<Connection> {
    let conn = Connection::open(path)?;
    conn.execute_batch(
        "PRAGMA journal_mode=WAL;
         PRAGMA synchronous=NORMAL;
         CREATE TABLE IF NOT EXISTS videos (
            id       TEXT PRIMARY KEY,
            path     TEXT NOT NULL,
            rel      TEXT NOT NULL,
            title    TEXT NOT NULL,
            ext      TEXT NOT NULL,
            size     INTEGER NOT NULL,
            mtime    INTEGER NOT NULL,
            duration REAL,
            width    INTEGER,
            height   INTEGER,
            probed   INTEGER NOT NULL DEFAULT 0,
            thumb    INTEGER NOT NULL DEFAULT 0,
            added_at INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS subtitles (
            video_id TEXT NOT NULL,
            idx      INTEGER NOT NULL,
            path     TEXT NOT NULL,
            label    TEXT NOT NULL,
            lang     TEXT NOT NULL,
            ext      TEXT NOT NULL,
            PRIMARY KEY (video_id, idx)
         );
         CREATE TABLE IF NOT EXISTS progress (
            device     TEXT NOT NULL,
            video_id   TEXT NOT NULL,
            position   REAL NOT NULL,
            duration   REAL,
            updated_at INTEGER NOT NULL,
            PRIMARY KEY (device, video_id)
         );
         CREATE TABLE IF NOT EXISTS groups (
            id         INTEGER PRIMARY KEY AUTOINCREMENT,
            name       TEXT NOT NULL UNIQUE,
            created_at INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS sessions (
            token      TEXT PRIMARY KEY,
            created_at INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS users (
            id         INTEGER PRIMARY KEY AUTOINCREMENT,
            username   TEXT NOT NULL UNIQUE,
            pass_hash  TEXT NOT NULL,
            created_at INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS user_groups (
            user_id  INTEGER NOT NULL,
            group_id INTEGER NOT NULL,
            perms    INTEGER NOT NULL DEFAULT 1,
            PRIMARY KEY (user_id, group_id)
         );
         CREATE TABLE IF NOT EXISTS storage_allocations (
            id           INTEGER PRIMARY KEY AUTOINCREMENT,
            group_id     INTEGER NOT NULL,
            delta_bytes  INTEGER NOT NULL,
            quota_before INTEGER NOT NULL,
            quota_after  INTEGER NOT NULL,
            operator     TEXT NOT NULL,
            note         TEXT NOT NULL DEFAULT '',
            created_at   INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS storage_disks (
            id           INTEGER PRIMARY KEY AUTOINCREMENT,
            kname        TEXT NOT NULL,
            device       TEXT NOT NULL,
            model        TEXT NOT NULL DEFAULT '',
            serial       TEXT NOT NULL DEFAULT '',
            size_bytes   INTEGER NOT NULL,
            usable_bytes INTEGER NOT NULL DEFAULT 0,
            fs           TEXT NOT NULL DEFAULT 'ext4',
            mount_dir    TEXT NOT NULL,
            status       TEXT NOT NULL DEFAULT 'ready',
            error        TEXT NOT NULL DEFAULT '',
            created_at   INTEGER NOT NULL,
            updated_at   INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS storage_blocks (
            id         INTEGER PRIMARY KEY AUTOINCREMENT,
            disk_id    INTEGER NOT NULL,
            group_id   INTEGER NOT NULL,
            size_bytes INTEGER NOT NULL,
            path       TEXT NOT NULL DEFAULT '',
            note       TEXT NOT NULL DEFAULT '',
            created_at INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS audit_logs (
            id       INTEGER PRIMARY KEY AUTOINCREMENT,
            ts       INTEGER NOT NULL,
            username TEXT NOT NULL DEFAULT '',
            role     TEXT NOT NULL DEFAULT '',
            action   TEXT NOT NULL,
            target   TEXT NOT NULL DEFAULT '',
            detail   TEXT NOT NULL DEFAULT '',
            ip       TEXT NOT NULL DEFAULT '',
            region   TEXT NOT NULL DEFAULT ''
         );
         CREATE INDEX IF NOT EXISTS idx_audit_ts ON audit_logs(ts);
         CREATE TABLE IF NOT EXISTS ip_geo (
            ip         TEXT PRIMARY KEY,
            region     TEXT NOT NULL,
            updated_at INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS settings (
            key   TEXT PRIMARY KEY,
            value TEXT NOT NULL DEFAULT ''
         );
         CREATE TABLE IF NOT EXISTS announcements (
            id         INTEGER PRIMARY KEY AUTOINCREMENT,
            title      TEXT NOT NULL,
            body       TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            created_by TEXT NOT NULL DEFAULT 'admin'
         );
         CREATE TABLE IF NOT EXISTS announcement_reads (
            announcement_id INTEGER NOT NULL,
            user_id         INTEGER NOT NULL,
            read_at         INTEGER NOT NULL,
            PRIMARY KEY (announcement_id, user_id)
         );
         CREATE TABLE IF NOT EXISTS download_requests (
            id          INTEGER PRIMARY KEY AUTOINCREMENT,
            user_id     INTEGER NOT NULL,
            username    TEXT NOT NULL,
            reason      TEXT NOT NULL DEFAULT '',
            status      TEXT NOT NULL DEFAULT 'pending',
            created_at  INTEGER NOT NULL,
            reviewed_at INTEGER,
            reviewed_by TEXT,
            review_note TEXT NOT NULL DEFAULT '',
            seen        INTEGER NOT NULL DEFAULT 0
         );
         CREATE TABLE IF NOT EXISTS video_variants (
            video_id   TEXT NOT NULL,
            quality    INTEGER NOT NULL,
            width      INTEGER NOT NULL,
            height     INTEGER NOT NULL,
            path       TEXT NOT NULL DEFAULT '',
            size       INTEGER NOT NULL DEFAULT 0,
            status     TEXT NOT NULL DEFAULT 'generating',
            error      TEXT NOT NULL DEFAULT '',
            created_at INTEGER NOT NULL,
            PRIMARY KEY (video_id, quality)
         );
         CREATE TABLE IF NOT EXISTS storage_sources (
            id         INTEGER PRIMARY KEY AUTOINCREMENT,
            name       TEXT NOT NULL UNIQUE,
            kind       TEXT NOT NULL,
            config     TEXT NOT NULL DEFAULT '{}',
            enabled    INTEGER NOT NULL DEFAULT 1,
            status     TEXT NOT NULL DEFAULT '',
            message    TEXT NOT NULL DEFAULT '',
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS favorites (
            user_id    INTEGER NOT NULL,
            video_id   TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            PRIMARY KEY (user_id, video_id)
         );
         CREATE TABLE IF NOT EXISTS password_policies (
            user_id        INTEGER PRIMARY KEY,
            min_length     INTEGER NOT NULL DEFAULT 8,
            require_upper  INTEGER NOT NULL DEFAULT 0,
            require_lower  INTEGER NOT NULL DEFAULT 0,
            require_digit  INTEGER NOT NULL DEFAULT 1,
            require_symbol INTEGER NOT NULL DEFAULT 0,
            expire_days    INTEGER NOT NULL DEFAULT 0,
            updated_at     INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS play_events (
            id       INTEGER PRIMARY KEY AUTOINCREMENT,
            ts       INTEGER NOT NULL,
            user_id  INTEGER,
            username TEXT NOT NULL DEFAULT '',
            role     TEXT NOT NULL DEFAULT '',
            video_id TEXT NOT NULL,
            title    TEXT NOT NULL DEFAULT '',
            group_id INTEGER,
            quality  INTEGER NOT NULL DEFAULT 0,
            ip       TEXT NOT NULL DEFAULT ''
         );
         CREATE INDEX IF NOT EXISTS idx_play_events_ts ON play_events(ts);
         CREATE INDEX IF NOT EXISTS idx_play_events_video ON play_events(video_id);
         CREATE TABLE IF NOT EXISTS watch_stats (
            day        TEXT NOT NULL,
            username   TEXT NOT NULL,
            role       TEXT NOT NULL DEFAULT '',
            video_id   TEXT NOT NULL,
            title      TEXT NOT NULL DEFAULT '',
            duration   REAL,
            max_pos    REAL NOT NULL DEFAULT 0,
            completed  INTEGER NOT NULL DEFAULT 0,
            updated_at INTEGER NOT NULL,
            PRIMARY KEY (day, username, video_id)
         );
         CREATE INDEX IF NOT EXISTS idx_watch_stats_day ON watch_stats(day);
         CREATE TABLE IF NOT EXISTS recycle_bin (
            id           INTEGER PRIMARY KEY AUTOINCREMENT,
            video_id     TEXT NOT NULL UNIQUE,
            title        TEXT NOT NULL DEFAULT '',
            rel          TEXT NOT NULL DEFAULT '',
            ext          TEXT NOT NULL DEFAULT '',
            size         INTEGER NOT NULL DEFAULT 0,
            group_id     INTEGER,
            deleted_by   TEXT NOT NULL DEFAULT '',
            deleted_at   INTEGER NOT NULL,
            path         TEXT NOT NULL DEFAULT '',
            recycle_path TEXT NOT NULL DEFAULT '',
            payload      TEXT NOT NULL DEFAULT '{}'
         );
         CREATE INDEX IF NOT EXISTS idx_recycle_deleted ON recycle_bin(deleted_at);
         CREATE TABLE IF NOT EXISTS shares (
            id             TEXT PRIMARY KEY,
            video_id       TEXT NOT NULL,
            title          TEXT NOT NULL DEFAULT '',
            created_by     TEXT NOT NULL DEFAULT 'admin',
            created_at     INTEGER NOT NULL,
            expires_at     INTEGER NOT NULL DEFAULT 0,
            password_hash  TEXT NOT NULL DEFAULT '',
            allow_download INTEGER NOT NULL DEFAULT 0,
            revoked        INTEGER NOT NULL DEFAULT 0,
            views          INTEGER NOT NULL DEFAULT 0,
            last_view_at   INTEGER NOT NULL DEFAULT 0
         );
         CREATE INDEX IF NOT EXISTS idx_shares_video ON shares(video_id);
         CREATE TABLE IF NOT EXISTS api_tokens (
            id           INTEGER PRIMARY KEY AUTOINCREMENT,
            name         TEXT NOT NULL DEFAULT '',
            token_hash   TEXT NOT NULL UNIQUE,
            prefix       TEXT NOT NULL DEFAULT '',
            created_at   INTEGER NOT NULL,
            last_used_at INTEGER NOT NULL DEFAULT 0,
            revoked      INTEGER NOT NULL DEFAULT 0
         );
         CREATE TABLE IF NOT EXISTS comments (
            id         INTEGER PRIMARY KEY AUTOINCREMENT,
            video_id   TEXT NOT NULL,
            user_id    INTEGER,
            username   TEXT NOT NULL DEFAULT '',
            content    TEXT NOT NULL,
            created_at INTEGER NOT NULL
         );
         CREATE INDEX IF NOT EXISTS idx_comments_video ON comments(video_id);
         CREATE TABLE IF NOT EXISTS danmaku (
            id         INTEGER PRIMARY KEY AUTOINCREMENT,
            video_id   TEXT NOT NULL,
            user_id    INTEGER,
            username   TEXT NOT NULL DEFAULT '',
            ts         REAL NOT NULL DEFAULT 0,
            text       TEXT NOT NULL,
            created_at INTEGER NOT NULL
         );
         CREATE INDEX IF NOT EXISTS idx_danmaku_video ON danmaku(video_id);"
    )?;
    // 老库迁移：补 group_id 列
    let has_group_col = {
        let mut stmt = conn.prepare("PRAGMA table_info(videos)")?;
        let names: Vec<String> = stmt
            .query_map([], |r| r.get::<_, String>(1))?
            .flatten()
            .collect();
        names.iter().any(|n| n == "group_id")
    };
    if !has_group_col {
        conn.execute_batch("ALTER TABLE videos ADD COLUMN group_id INTEGER;")?;
    }
    // 老库迁移：videos 补充媒体元数据（简介/标签/年份）与海报字段
    let vmeta_cols: Vec<String> = {
        let mut stmt = conn.prepare("PRAGMA table_info(videos)")?;
        let v: Vec<String> = stmt.query_map([], |r| r.get::<_, String>(1))?.flatten().collect();
        v
    };
    for (col, ddl) in [
        ("description", "ALTER TABLE videos ADD COLUMN description TEXT NOT NULL DEFAULT '';"),
        ("tags", "ALTER TABLE videos ADD COLUMN tags TEXT NOT NULL DEFAULT '';"),
        ("year", "ALTER TABLE videos ADD COLUMN year INTEGER;"),
        ("poster_path", "ALTER TABLE videos ADD COLUMN poster_path TEXT NOT NULL DEFAULT '';"),
        ("poster_ver", "ALTER TABLE videos ADD COLUMN poster_ver INTEGER NOT NULL DEFAULT 0;"),
        ("title_custom", "ALTER TABLE videos ADD COLUMN title_custom INTEGER NOT NULL DEFAULT 0;"),
        ("series", "ALTER TABLE videos ADD COLUMN series TEXT NOT NULL DEFAULT '';"),
        ("season", "ALTER TABLE videos ADD COLUMN season INTEGER;"),
        ("episode", "ALTER TABLE videos ADD COLUMN episode INTEGER;"),
        ("director", "ALTER TABLE videos ADD COLUMN director TEXT NOT NULL DEFAULT '';"),
        ("actors", "ALTER TABLE videos ADD COLUMN actors TEXT NOT NULL DEFAULT '';"),
        ("rating", "ALTER TABLE videos ADD COLUMN rating REAL;"),
    ] {
        if !vmeta_cols.iter().any(|n| n == col) {
            conn.execute_batch(ddl)?;
        }
    }
    // 老库迁移：video_variants 增加转码进度
    let vv_cols: Vec<String> = {
        let mut stmt = conn.prepare("PRAGMA table_info(video_variants)")?;
        let v: Vec<String> = stmt.query_map([], |r| r.get::<_, String>(1))?.flatten().collect();
        v
    };
    if !vv_cols.iter().any(|n| n == "progress") {
        conn.execute_batch("ALTER TABLE video_variants ADD COLUMN progress INTEGER NOT NULL DEFAULT 0;")?;
    }
    // 老库迁移：sessions 增加 role / user_id（旧 token 视为 admin）
    let sess_cols: Vec<String> = {
        let mut stmt = conn.prepare("PRAGMA table_info(sessions)")?;
        let v: Vec<String> = stmt.query_map([], |r| r.get::<_, String>(1))?.flatten().collect();
        v
    };
    if !sess_cols.iter().any(|n| n == "role") {
        conn.execute_batch("ALTER TABLE sessions ADD COLUMN role TEXT NOT NULL DEFAULT 'admin';")?;
    }
    if !sess_cols.iter().any(|n| n == "user_id") {
        conn.execute_batch("ALTER TABLE sessions ADD COLUMN user_id INTEGER;")?;
    }
    // 老库迁移：groups 增加资源上限与不足策略
    let gcols: Vec<String> = {
        let mut stmt = conn.prepare("PRAGMA table_info(groups)")?;
        let v: Vec<String> = stmt.query_map([], |r| r.get::<_, String>(1))?.flatten().collect();
        v
    };
    if !gcols.iter().any(|n| n == "quota_bytes") {
        conn.execute_batch("ALTER TABLE groups ADD COLUMN quota_bytes INTEGER NOT NULL DEFAULT 0;")?;
    }
    if !gcols.iter().any(|n| n == "policy") {
        conn.execute_batch("ALTER TABLE groups ADD COLUMN policy TEXT NOT NULL DEFAULT 'reject';")?;
    }
    // 老库迁移：users 增加下载权限标记（默认关闭，管理员审核申请或手动开通）
    let ucols: Vec<String> = {
        let mut stmt = conn.prepare("PRAGMA table_info(users)")?;
        let v: Vec<String> = stmt.query_map([], |r| r.get::<_, String>(1))?.flatten().collect();
        v
    };
    if !ucols.iter().any(|n| n == "can_download") {
        conn.execute_batch("ALTER TABLE users ADD COLUMN can_download INTEGER NOT NULL DEFAULT 0;")?;
    }
    // 老库迁移：users 增加密码最后修改时间（用于密码有效期策略）
    if !ucols.iter().any(|n| n == "pass_changed_at") {
        conn.execute_batch("ALTER TABLE users ADD COLUMN pass_changed_at INTEGER NOT NULL DEFAULT 0;")?;
        conn.execute_batch("UPDATE users SET pass_changed_at = created_at WHERE pass_changed_at = 0;")?;
    }
    // 老库迁移：users 增加禁用标记（禁用后无法登录，已有会话失效）
    if !ucols.iter().any(|n| n == "disabled") {
        conn.execute_batch("ALTER TABLE users ADD COLUMN disabled INTEGER NOT NULL DEFAULT 0;")?;
    }
    Ok(conn)
}

// ───────────────────────────── 工具函数 ─────────────────────────────

fn fnv1a(s: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn video_id(rel: &str) -> String {
    format!("{:016x}", fnv1a(rel))
}

fn mime_for(ext: &str) -> &'static str {
    match ext {
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "mkv" => "video/x-matroska",
        "mov" => "video/quicktime",
        "ts" | "m2ts" => "video/mp2t",
        "ogv" => "video/ogg",
        "avi" => "video/x-msvideo",
        "flv" => "video/x-flv",
        "wmv" => "video/x-ms-wmv",
        "mpg" | "mpeg" => "video/mpeg",
        "3gp" => "video/3gpp",
        _ => "application/octet-stream",
    }
}

fn err_json(status: StatusCode, msg: &str) -> Response {
    (status, Json(json!({ "error": msg }))).into_response()
}

fn device_id(headers: &HeaderMap) -> String {
    headers
        .get("x-device-id")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().chars().take(64).collect::<String>())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "anonymous".into())
}

fn parse_hms(s: &str) -> Option<f64> {
    let s = s.trim();
    let end = s.find(',').unwrap_or(s.len());
    let t = s[..end].trim();
    let parts: Vec<&str> = t.split(':').collect();
    if parts.len() != 3 {
        return None;
    }
    let h: f64 = parts[0].parse().ok()?;
    let m: f64 = parts[1].parse().ok()?;
    let sec: f64 = parts[2].parse().ok()?;
    Some(h * 3600.0 + m * 60.0 + sec)
}

// ───────────────────────────── 扫描 ─────────────────────────────

struct Found {
    path: PathBuf,
    rel: String,
    title: String,
    ext: String,
    size: i64,
    mtime: i64,
}

fn walk(dir: &FsPath, out: &mut Vec<PathBuf>) {
    let rd = match fs::read_dir(dir) {
        Ok(r) => r,
        Err(_) => return,
    };
    for e in rd.flatten() {
        let name = e.file_name();
        let name_str = name.to_string_lossy();
        if name_str.starts_with('.') {
            continue;
        }
        let p = e.path();
        match e.file_type() {
            Ok(t) if t.is_dir() => walk(&p, out),
            Ok(t) if t.is_file() => out.push(p),
            _ => {}
        }
        if out.len() > 200_000 {
            return;
        }
    }
}

/// extra: 额外扫描根（扩容硬盘上的存储块目录），每项为 (块目录, rel 前缀如 "blk-3")
fn scan_dirs_with(cfg: &Config, extra: &[(PathBuf, String)]) -> Vec<Found> {
    let mut out = Vec::new();
    let multi = cfg.media.len() > 1;
    for root in &cfg.media {
        if !root.is_dir() {
            continue;
        }
        let root_name = root
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "media".into());
        let mut files = Vec::new();
        walk(root, &mut files);
        files.sort();
        for p in files {
            let ext = p
                .extension()
                .map(|e| e.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            if !VIDEO_EXTS.contains(&ext.as_str()) {
                continue;
            }
            let md = match fs::metadata(&p) {
                Ok(m) if m.len() > 0 => m,
                _ => continue,
            };
            let rel_file = p.strip_prefix(root).unwrap_or(&p);
            let rel_inner = rel_file
                .components()
                .map(|c| c.as_os_str().to_string_lossy().to_string())
                .collect::<Vec<_>>()
                .join("/");
            let rel = if multi {
                format!("{root_name}/{rel_inner}")
            } else {
                rel_inner
            };
            let size = md.len() as i64;
            let mtime = md
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            let title = p
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| rel.clone());
            out.push(Found {
                path: p,
                rel,
                title,
                ext,
                size,
                mtime,
            });
        }
    }
    // 存储块目录（来自扩容硬盘）
    for (dir, prefix) in extra {
        if !dir.is_dir() {
            continue;
        }
        let mut files = Vec::new();
        walk(dir, &mut files);
        files.sort();
        for p in files {
            let ext = p
                .extension()
                .map(|e| e.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            if !VIDEO_EXTS.contains(&ext.as_str()) {
                continue;
            }
            let md = match fs::metadata(&p) {
                Ok(m) if m.len() > 0 => m,
                _ => continue,
            };
            let rel_file = p.strip_prefix(dir).unwrap_or(&p);
            let rel_inner = rel_file
                .components()
                .map(|c| c.as_os_str().to_string_lossy().to_string())
                .collect::<Vec<_>>()
                .join("/");
            let rel = format!("{prefix}/{rel_inner}");
            let size = md.len() as i64;
            let mtime = md
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            let title = p
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| rel.clone());
            out.push(Found {
                path: p,
                rel,
                title,
                ext,
                size,
                mtime,
            });
        }
    }
    out
}

struct SubFound {
    path: String,
    label: String,
    lang: String,
    ext: String,
}

fn lang3_to_2(s: &str) -> &'static str {
    match s {
        "eng" => "en",
        "chi" | "chs" | "zho" => "zh",
        "cht" => "zh-Hant",
        "jpn" => "ja",
        "kor" => "ko",
        "fre" | "fra" => "fr",
        "ger" | "deu" => "de",
        "spa" => "es",
        "rus" => "ru",
        "por" => "pt",
        "ita" => "it",
        _ => "und",
    }
}

fn lang_label(tail: &str) -> (String, String) {
    let raw = tail.trim();
    if raw.is_empty() {
        return ("默认字幕".into(), "und".into());
    }
    if raw.contains("简体") || raw.eq_ignore_ascii_case("中文") {
        return ("中文".into(), "zh".into());
    }
    if raw.contains("繁体") || raw.contains("繁體") {
        return ("繁體中文".into(), "zh-Hant".into());
    }
    let t = raw.to_lowercase().replace('_', "-");
    let first = t.split('-').next().unwrap_or("");
    let (name, lang): (&str, &str) = match first {
        "zh" | "chi" | "chs" | "zho" => {
            if t.contains("hant") || t.contains("tw") || t.contains("hk") || t.contains("cht") {
                ("繁體中文", "zh-Hant")
            } else {
                ("中文", "zh")
            }
        }
        "cht" => ("繁體中文", "zh-Hant"),
        "en" | "eng" => ("English", "en"),
        "ja" | "jp" | "jpn" => ("日本語", "ja"),
        "ko" | "kor" => ("한국어", "ko"),
        "fr" | "fra" | "fre" => ("Français", "fr"),
        "de" | "deu" | "ger" => ("Deutsch", "de"),
        "es" | "spa" => ("Español", "es"),
        "ru" | "rus" => ("Русский", "ru"),
        "pt" | "por" => ("Português", "pt"),
        "it" | "ita" => ("Italiano", "it"),
        _ => {
            let lg = if (2..=3).contains(&first.len())
                && first.chars().all(|c| c.is_ascii_alphabetic())
            {
                if first.len() == 3 {
                    lang3_to_2(first)
                } else {
                    return (raw.to_string(), first.to_string());
                }
            } else {
                "und"
            };
            (raw, lg)
        }
    };
    (name.to_string(), lang.to_string())
}

fn find_subtitles(video: &FsPath) -> Vec<SubFound> {
    let mut out = Vec::new();
    let vstem = match video.file_stem() {
        Some(s) => s.to_string_lossy().to_string(),
        None => return out,
    };
    let dir = match video.parent() {
        Some(d) => d,
        None => return out,
    };
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return out,
    };
    // (优先级, 文件名, 后缀标记)
    let mut cands: Vec<(u8, String, String)> = Vec::new();
    for e in entries.flatten() {
        let p = e.path();
        if !p.is_file() {
            continue;
        }
        let ext = p
            .extension()
            .map(|x| x.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        if !SUB_EXTS.contains(&ext.as_str()) {
            continue;
        }
        let stem = match p.file_stem() {
            Some(s) => s.to_string_lossy().to_string(),
            None => continue,
        };
        let fname = e.file_name().to_string_lossy().to_string();
        if stem == vstem {
            // 同名文件优先按扩展名排序 vtt > srt > ass
            let order = match ext.as_str() {
                "vtt" => 0,
                "srt" => 1,
                _ => 2,
            };
            cands.push((order, fname, String::new()));
        } else if stem.starts_with(&vstem) {
            let rest = &stem[vstem.len()..];
            if let Some(tail) = rest.strip_prefix('.') {
                if !tail.is_empty() {
                    cands.push((3, fname, tail.to_string()));
                }
            }
        }
    }
    cands.sort();
    let mut used: HashMap<String, u32> = HashMap::new();
    for (_, fname, tail) in cands {
        let path = dir.join(&fname).to_string_lossy().to_string();
        let ext = FsPath::new(&fname)
            .extension()
            .map(|x| x.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        let (mut label, lang) = lang_label(&tail);
        let c = used.entry(label.clone()).or_insert(0);
        *c += 1;
        if *c > 1 {
            label = format!("{} ({})", label, *c);
        }
        out.push(SubFound {
            path,
            label,
            lang,
            ext,
        });
    }
    out
}

// ───────────────────────────── ffmpeg ─────────────────────────────

fn parse_probe_text(text: &str) -> (Option<f64>, Option<u32>, Option<u32>) {
    let mut duration = None;
    let mut width = None;
    let mut height = None;
    for line in text.lines() {
        if duration.is_none() {
            if let Some(p) = line.find("Duration: ") {
                let v = &line[p + 10..];
                if !v.trim_start().starts_with("N/A") {
                    duration = parse_hms(v);
                }
            }
        }
        if width.is_none() && line.contains("Video:") {
            for tok in line.split(|c: char| c == ' ' || c == ',' || c == '(') {
                let t = tok.trim();
                if let Some((a, b)) = t.split_once('x') {
                    if !a.is_empty()
                        && !b.is_empty()
                        && a.chars().all(|c| c.is_ascii_digit())
                        && b.chars().all(|c| c.is_ascii_digit())
                    {
                        if let (Ok(w), Ok(h)) = (a.parse::<u32>(), b.parse::<u32>()) {
                            if (16..20000).contains(&w) && (16..20000).contains(&h) {
                                width = Some(w);
                                height = Some(h);
                                break;
                            }
                        }
                    }
                }
            }
        }
    }
    (duration, width, height)
}

fn ffmpeg_probe(ffmpeg: &str, path: &FsPath) -> (Option<f64>, Option<u32>, Option<u32>) {
    match std::process::Command::new(ffmpeg)
        .args(["-hide_banner", "-i"])
        .arg(path)
        .output()
    {
        Ok(o) => {
            let text = String::from_utf8_lossy(&o.stderr);
            parse_probe_text(&text)
        }
        Err(_) => (None, None, None),
    }
}

fn make_thumb(ffmpeg: &str, src: &FsPath, out: &FsPath, duration: Option<f64>) -> bool {
    let mut seeks: Vec<f64> = Vec::new();
    if let Some(d) = duration {
        if d > 2.0 {
            seeks.push((d * 0.12).clamp(1.0, 60.0));
        }
    }
    seeks.push(0.0);
    // 临时文件保持 .jpg 后缀，ffmpeg 依据后缀选择封装格式
    let tmp_path = out.with_extension(format!("{}.tmp.jpg", std::process::id()));
    for s in seeks {
        let _ = fs::remove_file(&tmp_path);
        let status = std::process::Command::new(ffmpeg)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-ss",
                &format!("{s:.2}"),
                "-i",
            ])
            .arg(src)
            .args([
                "-frames:v",
                "1",
                "-vf",
                "scale=480:-2",
                "-q:v",
                "6",
                "-y",
            ])
            .arg(&tmp_path)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        if matches!(status, Ok(s) if s.success()) {
            if let Ok(md) = fs::metadata(&tmp_path) {
                if md.len() > 800 {
                    if fs::rename(&tmp_path, out).is_ok() {
                        return true;
                    }
                }
            }
        }
    }
    let _ = fs::remove_file(&tmp_path);
    false
}

// ───────────────────────────── 外部存储接入（文件存储 / 对象存储） ─────────────────────────────

#[derive(Clone)]
struct SourceRow {
    id: i64,
    name: String,
    kind: String,
    config: Value,
    enabled: bool,
    status: String,
    message: String,
}

fn list_source_rows(db: &Connection) -> Vec<SourceRow> {
    let mut out = Vec::new();
    if let Ok(mut stmt) = db.prepare(
        "SELECT id, name, kind, config, enabled, status, message FROM storage_sources ORDER BY id",
    ) {
        if let Ok(iter) = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, String>(6)?,
            ))
        }) {
            for (id, name, kind, config, enabled, status, message) in iter.flatten() {
                out.push(SourceRow {
                    id,
                    name,
                    kind,
                    config: serde_json::from_str(&config).unwrap_or(Value::Null),
                    enabled: enabled != 0,
                    status,
                    message,
                });
            }
        }
    }
    out
}

fn source_row_by_id(db: &Connection, id: i64) -> Option<SourceRow> {
    list_source_rows(db).into_iter().find(|s| s.id == id)
}

#[derive(Clone)]
struct S3Cfg {
    endpoint: String,
    region: String,
    bucket: String,
    ak: String,
    sk: String,
    prefix: String,
}

fn s3_cfg_from(v: &Value) -> Option<S3Cfg> {
    let get = |k: &str| {
        v.get(k)
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .trim()
            .to_string()
    };
    let endpoint = get("endpoint").trim_end_matches('/').to_string();
    let bucket = get("bucket");
    let ak = get("access_key");
    let sk = get("secret_key");
    if endpoint.is_empty() || bucket.is_empty() || ak.is_empty() || sk.is_empty() {
        return None;
    }
    let r = get("region");
    let region = if r.is_empty() { "us-east-1".to_string() } else { r };
    let prefix = get("prefix").trim_matches('/').to_string();
    Some(S3Cfg {
        endpoint,
        region,
        bucket,
        ak,
        sk,
        prefix,
    })
}

fn pct_encode_key(s: &str) -> String {
    let mut out = String::new();
    for &b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'/') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

fn xml_unescape(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&")
}

fn xml_tag<'a>(seg: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let i = seg.find(&open)? + open.len();
    let j = seg[i..].find(&close)? + i;
    Some(&seg[i..j])
}

/// 解析 ISO8601 "YYYY-MM-DDTHH:MM:SS" 为 epoch 秒（按 UTC，忽略时区后缀）
fn parse_iso_date(s: &str) -> i64 {
    if s.len() < 19 {
        return 0;
    }
    let num = |a: usize, n: usize| -> i64 { s.get(a..a + n).and_then(|x| x.parse::<i64>().ok()).unwrap_or(0) };
    let (y, m, d) = (num(0, 4), num(5, 2), num(8, 2));
    let (hh, mm, ss) = (num(11, 2), num(14, 2), num(17, 2));
    let y2 = if m <= 2 { y - 1 } else { y };
    let era = if y2 >= 0 { y2 } else { y2 - 399 } / 400;
    let yoe = y2 - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    days * 86400 + hh * 3600 + mm * 60 + ss
}

fn curl_sig_args(cfg: &S3Cfg) -> Vec<String> {
    vec![
        "--aws-sigv4".into(),
        format!("aws:amz:{}:s3", cfg.region),
        "--user".into(),
        format!("{}:{}", cfg.ak, cfg.sk),
    ]
}

fn s3_object_url(cfg: &S3Cfg, key: &str) -> String {
    format!(
        "{}/{}/{}",
        cfg.endpoint,
        pct_encode_key(&cfg.bucket),
        pct_encode_key(key)
    )
}

/// 列出 S3 对象（单页最多 1000）；返回 (视频对象 [(key,size,mtime)], 下一页 token)
fn s3_list_videos(
    cfg: &S3Cfg,
    token: Option<&str>,
    max_keys: u32,
) -> Result<(Vec<(String, i64, i64)>, Option<String>), String> {
    let mut url = format!(
        "{}/{}/?list-type=2&max-keys={}",
        cfg.endpoint,
        pct_encode_key(&cfg.bucket),
        max_keys
    );
    if !cfg.prefix.is_empty() {
        url.push_str(&format!("&prefix={}", pct_encode_key(&format!("{}/", cfg.prefix))));
    }
    if let Some(t) = token {
        url.push_str(&format!("&continuation-token={}", pct_encode_key(t)));
    }
    let mut args = vec!["-sS".to_string(), "--max-time".into(), "60".into()];
    args.extend(curl_sig_args(cfg));
    args.push(url);
    let out = std::process::Command::new("curl")
        .args(&args)
        .output()
        .map_err(|e| format!("无法执行 curl（对象存储依赖系统 curl ≥7.75，支持 --aws-sigv4）: {e}"))?;
    if !out.status.success() {
        let e = String::from_utf8_lossy(&out.stderr);
        return Err(if e.trim().is_empty() {
            format!("curl 退出码 {}", out.status.code().unwrap_or(-1))
        } else {
            e.chars().take(200).collect()
        });
    }
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    if text.contains("<Error>") || text.contains("<Error ") {
        let code = xml_tag(&text, "Code").unwrap_or("Error");
        let msg = xml_tag(&text, "Message").unwrap_or("");
        return Err(format!("S3 返回错误 {code}: {msg}").trim().to_string());
    }
    if !text.contains("<ListBucketResult") {
        return Err(format!("非预期的响应：{}", text.chars().take(120).collect::<String>()));
    }
    let mut items = Vec::new();
    for seg_full in text.split("<Contents>").skip(1) {
        let seg = seg_full.split("</Contents>").next().unwrap_or(seg_full);
        let key = match xml_tag(seg, "Key") {
            Some(k) => xml_unescape(k),
            None => continue,
        };
        let size: i64 = xml_tag(seg, "Size").and_then(|s| s.parse().ok()).unwrap_or(0);
        let mtime = xml_tag(seg, "LastModified").map(parse_iso_date).unwrap_or(0);
        let ext = FsPath::new(&key)
            .extension()
            .map(|e| e.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        if VIDEO_EXTS.contains(&ext.as_str()) {
            items.push((key, size, mtime));
        }
    }
    let truncated = xml_tag(&text, "IsTruncated").map(|s| s == "true").unwrap_or(false);
    let next = if truncated {
        xml_tag(&text, "NextContinuationToken").map(xml_unescape)
    } else {
        None
    };
    Ok((items, next))
}

/// 列出某源下全部视频对象（最多 50 页 ≈ 5 万对象）
fn s3_list_all_videos(cfg: &S3Cfg) -> Result<Vec<(String, i64, i64)>, String> {
    let mut all = Vec::new();
    let mut token: Option<String> = None;
    for _ in 0..50 {
        let (mut items, next) = s3_list_videos(cfg, token.as_deref(), 1000)?;
        all.append(&mut items);
        match next {
            Some(t) if !t.is_empty() => token = Some(t),
            _ => break,
        }
    }
    Ok(all)
}

/// 对象是否可访问（HEAD），返回 HTTP 状态码
fn s3_head_status(cfg: &S3Cfg, key: &str) -> u16 {
    let mut args = vec![
        "-sS".to_string(),
        "-o".into(),
        "/dev/null".into(),
        "-I".into(),
        "-w".into(),
        "%{http_code}".into(),
        "--max-time".into(),
        "15".into(),
    ];
    args.extend(curl_sig_args(cfg));
    args.push(s3_object_url(cfg, key));
    let out = std::process::Command::new("curl")
        .args(&args)
        .output()
        .ok();
    match out {
        Some(o) => String::from_utf8_lossy(&o.stdout).trim().parse::<u16>().unwrap_or(0),
        None => 0,
    }
}

fn s3_get_command(cfg: &S3Cfg, key: &str, range: Option<(u64, u64)>) -> tokio::process::Command {
    let mut c = tokio::process::Command::new("curl");
    c.args(["-sS", "--max-time", "0"]);
    c.args(curl_sig_args(cfg).iter().map(|s| s.as_str()));
    if let Some((s, e)) = range {
        c.arg("-H").arg(format!("Range: bytes={s}-{e}"));
    }
    c.arg("-o").arg("-");
    c.arg(s3_object_url(cfg, key));
    c.stdout(std::process::Stdio::piped());
    c.stderr(std::process::Stdio::null());
    c
}

fn parse_s3_path(path: &str) -> Option<(i64, String)> {
    let rest = path.strip_prefix("s3://")?;
    let (sid, key) = rest.split_once('/')?;
    Some((sid.parse::<i64>().ok()?, key.to_string()))
}

#[derive(Deserialize)]
struct SourceBody {
    #[serde(default)]
    kind: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    endpoint: Option<String>,
    #[serde(default)]
    region: Option<String>,
    #[serde(default)]
    bucket: Option<String>,
    #[serde(default)]
    access_key: Option<String>,
    #[serde(default)]
    secret_key: Option<String>,
    #[serde(default)]
    prefix: Option<String>,
}

async fn admin_source_list(State(st): State<AppState>) -> Json<Value> {
    let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
    let rows = list_source_rows(&db);
    let mut out = Vec::new();
    for s in rows {
        let mut cfg = s.config.clone();
        if s.kind == "s3" {
            if let Some(obj) = cfg.as_object_mut() {
                if obj.get("secret_key").is_some() {
                    obj.insert("secret_key".into(), json!("******"));
                }
            }
        }
        let cnt: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM videos WHERE rel LIKE ?1",
                params![format!("src-{}/%", s.id)],
                |r| r.get(0),
            )
            .unwrap_or(0);
        out.push(json!({
            "id": s.id, "name": s.name, "kind": s.kind, "config": cfg, "enabled": s.enabled,
            "status": s.status, "message": s.message, "videos": cnt
        }));
    }
    Json(json!({ "sources": out }))
}

async fn admin_source_create(
    State(st): State<AppState>,
    Extension(ci): Extension<ClientIp>,
    Json(b): Json<SourceBody>,
) -> Response {
    let name = b.name.trim().to_string();
    if name.is_empty() || char_len(&name) > 40 {
        return err_json(StatusCode::BAD_REQUEST, "存储源名称需为 1–40 字");
    }
    let kind = b.kind.trim().to_lowercase();
    let (config, summary) = match kind.as_str() {
        "fs" => {
            let path = b.path.unwrap_or_default().trim().to_string();
            if path.is_empty() || !path.starts_with('/') {
                return err_json(StatusCode::BAD_REQUEST, "请填写文件存储的绝对路径（如 /mnt/nas/videos）");
            }
            if !FsPath::new(&path).is_dir() {
                return err_json(
                    StatusCode::BAD_REQUEST,
                    &format!("目录不存在或不是文件夹：{path}（请先在服务器上挂载 NFS/SMB 或创建目录）"),
                );
            }
            (json!({ "path": path }), format!("文件存储 {path}"))
        }
        "s3" => {
            let endpoint = b.endpoint.unwrap_or_default().trim().trim_end_matches('/').to_string();
            if !(endpoint.starts_with("http://") || endpoint.starts_with("https://")) {
                return err_json(StatusCode::BAD_REQUEST, "Endpoint 需以 http:// 或 https:// 开头（如 http://minio:9000）");
            }
            let bucket = b.bucket.unwrap_or_default().trim().to_string();
            let ak = b.access_key.unwrap_or_default().trim().to_string();
            let sk = b.secret_key.unwrap_or_default().trim().to_string();
            if bucket.is_empty() {
                return err_json(StatusCode::BAD_REQUEST, "请填写 Bucket 名称");
            }
            if ak.is_empty() || sk.is_empty() {
                return err_json(StatusCode::BAD_REQUEST, "请填写 Access Key 与 Secret Key");
            }
            let region = {
                let r = b.region.unwrap_or_default().trim().to_string();
                if r.is_empty() { "us-east-1".to_string() } else { r }
            };
            let prefix = b.prefix.unwrap_or_default().trim().trim_matches('/').to_string();
            let summary = format!("对象存储 {endpoint}/{bucket}{}", if prefix.is_empty() { String::new() } else { format!("/{prefix}") });
            (
                json!({
                    "endpoint": endpoint, "region": region, "bucket": bucket,
                    "access_key": ak, "secret_key": sk, "prefix": prefix
                }),
                summary,
            )
        }
        _ => return err_json(StatusCode::BAD_REQUEST, "存储类型仅支持 fs（文件存储）或 s3（对象存储）"),
    };
    let id = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let now = now_secs();
        match db.execute(
            "INSERT INTO storage_sources(name, kind, config, enabled, status, message, created_at, updated_at) VALUES(?1,?2,?3,1,'','',?4,?4)",
            params![name, kind, config.to_string(), now],
        ) {
            Ok(_) => db.last_insert_rowid(),
            Err(e) if e.to_string().contains("UNIQUE") => {
                return err_json(StatusCode::CONFLICT, "存储源名称已存在");
            }
            Err(e) => return err_json(StatusCode::INTERNAL_SERVER_ERROR, &format!("保存失败: {e}")),
        }
    };
    audit_log(&st, &ci.0, "admin", "admin", "接入存储源", &name, &summary);
    Json(json!({ "ok": true, "id": id })).into_response()
}

async fn admin_source_test(
    State(st): State<AppState>,
    Path(id): Path<i64>,
) -> Response {
    let src = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        source_row_by_id(&db, id)
    };
    let src = match src {
        Some(s) => s,
        None => return err_json(StatusCode::NOT_FOUND, "存储源不存在"),
    };
    let (ok, message): (bool, String) = match src.kind.as_str() {
        "fs" => {
            let p = src.config.get("path").and_then(|x| x.as_str()).unwrap_or("").to_string();
            if p.is_empty() || !FsPath::new(&p).is_dir() {
                (false, format!("目录不存在或不可访问：{p}"))
            } else {
                match fs::read_dir(&p) {
                    Ok(rd) => {
                        let mut cnt = 0usize;
                        for e in rd.flatten() {
                            let pe = e.path();
                            if pe.is_file() {
                                let ext = pe
                                    .extension()
                                    .map(|x| x.to_string_lossy().to_lowercase())
                                    .unwrap_or_default();
                                if VIDEO_EXTS.contains(&ext.as_str()) {
                                    cnt += 1;
                                }
                            }
                        }
                        (true, format!("目录可访问：{p}（直接包含 {cnt} 个视频文件，子目录在扫描时递归计入）"))
                    }
                    Err(e) => (false, format!("目录不可读：{e}")),
                }
            }
        }
        "s3" => match s3_cfg_from(&src.config) {
            None => (false, "对象存储配置不完整（endpoint/bucket/access_key/secret_key 必填）".into()),
            Some(c) => {
                let (ep, bucket) = (c.endpoint.clone(), c.bucket.clone());
                let res = tokio::task::spawn_blocking(move || s3_list_videos(&c, None, 1))
                    .await
                    .unwrap_or_else(|e| Err(format!("任务异常: {e}")));
                match res {
                    Ok(_) => (true, format!("连接正常：{ep}/{bucket}（签名与列出对象均成功）")),
                    Err(e) => (false, format!("连接失败：{e}")),
                }
            }
        },
        _ => (false, "未知存储类型".into()),
    };
    {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let _ = db.execute(
            "UPDATE storage_sources SET status=?2, message=?3, updated_at=?4 WHERE id=?1",
            params![id, if ok { "ok" } else { "error" }, message, now_secs()],
        );
    }
    Json(json!({ "ok": ok, "message": message })).into_response()
}

async fn admin_source_delete(
    State(st): State<AppState>,
    Extension(ci): Extension<ClientIp>,
    Path(id): Path<i64>,
) -> Response {
    let src = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        source_row_by_id(&db, id)
    };
    let src = match src {
        Some(s) => s,
        None => return err_json(StatusCode::NOT_FOUND, "存储源不存在"),
    };
    let like = format!("src-{}/%", src.id);
    let ids: Vec<String> = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let mut v = Vec::new();
        if let Ok(mut stmt) = db.prepare("SELECT id FROM videos WHERE rel LIKE ?1") {
            if let Ok(iter) = stmt.query_map(params![like], |r| r.get::<_, String>(0)) {
                for x in iter.flatten() {
                    v.push(x);
                }
            }
        }
        v
    };
    // 只删除入库记录/缩略图/清晰度缓存，不删除外部存储中的原始文件
    for vid in &ids {
        purge_variants(&st, vid);
        let _ = fs::remove_file(st.cfg.data.join("thumbs").join(format!("{vid}.jpg")));
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let _ = db.execute("DELETE FROM videos WHERE id=?1", params![vid]);
        let _ = db.execute("DELETE FROM subtitles WHERE video_id=?1", params![vid]);
        let _ = db.execute("DELETE FROM progress WHERE video_id=?1", params![vid]);
        let _ = db.execute("DELETE FROM favorites WHERE video_id=?1", params![vid]);
    }
    {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let _ = db.execute("DELETE FROM storage_sources WHERE id=?1", params![id]);
    }
    audit_log(
        &st,
        &ci.0,
        "admin",
        "admin",
        "移除存储源",
        &src.name,
        &format!(
            "{} · 移除入库记录 {} 条（外部文件保留）",
            if src.kind == "fs" { "文件存储" } else { "对象存储" },
            ids.len()
        ),
    );
    Json(json!({ "ok": true, "removed_videos": ids.len() })).into_response()
}

// ───────────────────────────── 媒体元数据 / 海报 / 收藏（发现能力） ─────────────────────────────

fn norm_tags(raw: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for t in raw.split(|c| c == ',' || c == '，' || c == ';' || c == '；' || c == '|' || c == '\n') {
        let t = t.trim();
        if t.is_empty() {
            continue;
        }
        let t: String = t.chars().take(20).collect();
        if !out.iter().any(|x| x.eq_ignore_ascii_case(&t)) {
            out.push(t);
        }
        if out.len() >= 12 {
            break;
        }
    }
    out
}

/// 同目录下查找同名字幕/图片/海报（支持 <stem>.<ext> 与 <stem>-poster.<ext>）
fn find_sidecar_file(video_path: &FsPath, exts: &[&str], suffixes: &[&str]) -> Option<PathBuf> {
    let dir = video_path.parent()?;
    let stem = video_path.file_stem()?.to_string_lossy().to_string();
    for suffix in suffixes {
        for ext in exts {
            for e in [ext.to_string(), ext.to_uppercase()] {
                let cand = dir.join(format!("{stem}{suffix}.{e}"));
                if cand.is_file() {
                    return Some(cand);
                }
            }
        }
    }
    None
}

fn find_sidecar_poster(video_path: &FsPath) -> Option<PathBuf> {
    find_sidecar_file(video_path, &["jpg", "jpeg", "png", "webp"], &["", "-poster"])
}

/// 读取同名 .nfo（Kodi/Jellyfin 风格）中的 plot / genre / tag / year，用于自动补全元数据
fn read_nfo_meta(video_path: &FsPath) -> (String, String, Option<i64>) {
    let nfo = match find_sidecar_file(video_path, &["nfo"], &[""]) {
        Some(p) => p,
        None => return (String::new(), String::new(), None),
    };
    let bytes = match fs::read(&nfo) {
        Ok(b) => b,
        Err(_) => return (String::new(), String::new(), None),
    };
    let text = decode_text(&bytes);
    let plot = xml_tag(&text, "plot")
        .or_else(|| xml_tag(&text, "outline"))
        .map(|s| xml_unescape(s).trim().to_string())
        .unwrap_or_default();
    let mut tag_csv_parts: Vec<String> = Vec::new();
    for tag in ["genre", "tag"] {
        let open = format!("<{tag}>");
        let close = format!("</{tag}>");
        for seg in text.split(&open).skip(1) {
            if let Some(v) = seg.split(&close).next() {
                // genre 常见 “纪录片/培训” 这类多值写法，额外按 / 拆分
                let mut raw = xml_unescape(v);
                if tag == "genre" {
                    raw = raw.replace('/', ",");
                }
                for t in norm_tags(&raw) {
                    if !tag_csv_parts.iter().any(|x| x.eq_ignore_ascii_case(&t)) {
                        tag_csv_parts.push(t);
                    }
                }
            }
            if tag_csv_parts.len() >= 12 {
                break;
            }
        }
    }
    let year = xml_tag(&text, "year")
        .and_then(|s| s.trim().parse::<i64>().ok())
        .filter(|y| (1900..=2100).contains(y));
    (plot.chars().take(2000).collect(), tag_csv_parts.join(","), year)
}

fn image_mime_for_ext(ext: &str) -> &'static str {
    match ext.to_lowercase().as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "webp" => "image/webp",
        _ => "application/octet-stream",
    }
}

// 视频海报（管理员上传的自定义海报优先；否则为扫描发现的同目录同名海报文件）
async fn api_video_poster(
    State(st): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
) -> Response {
    let row: Option<(String, Option<i64>)> = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        db.query_row(
            "SELECT poster_path, group_id FROM videos WHERE id=?1",
            params![id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .ok()
    };
    let (ppath, gid) = match row {
        Some(x) => x,
        None => return err_json(StatusCode::NOT_FOUND, "未设置海报"),
    };
    if ppath.is_empty() || !can_view_video(&st, &actor, gid) {
        return err_json(StatusCode::NOT_FOUND, "未设置海报");
    }
    let ext = FsPath::new(&ppath)
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    match tokio::fs::read(&ppath).await {
        Ok(bytes) if !bytes.is_empty() => Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, image_mime_for_ext(&ext))
            .header(header::CACHE_CONTROL, "public, max-age=86400")
            .body(Body::from(bytes))
            .unwrap(),
        _ => err_json(StatusCode::NOT_FOUND, "海报文件不存在"),
    }
}

async fn admin_video_poster_upload(
    State(st): State<AppState>,
    Extension(ci): Extension<ClientIp>,
    Path(id): Path<String>,
    mut mp: Multipart,
) -> Response {
    let vtitle: Option<String> = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        db.query_row("SELECT title FROM videos WHERE id=?1", params![id], |r| r.get(0)).ok()
    };
    let vtitle = match vtitle {
        Some(t) => t,
        None => return err_json(StatusCode::NOT_FOUND, "视频不存在"),
    };
    let mut data: Vec<u8> = Vec::new();
    let mut got_file = false;
    loop {
        let mut field = match mp.next_field().await {
            Ok(Some(f)) => f,
            Ok(None) => break,
            Err(e) => return err_json(StatusCode::BAD_REQUEST, &format!("上传数据解析失败: {e}")),
        };
        if field.file_name().is_none() {
            continue;
        }
        got_file = true;
        loop {
            match field.chunk().await {
                Ok(Some(chunk)) => {
                    if data.len() + chunk.len() > 2 * 1024 * 1024 {
                        return err_json(StatusCode::BAD_REQUEST, "海报文件不能超过 2 MB");
                    }
                    data.extend_from_slice(&chunk);
                }
                Ok(None) => break,
                Err(e) => return err_json(StatusCode::BAD_REQUEST, &format!("传输中断: {e}")),
            }
        }
        break;
    }
    if !got_file || data.is_empty() {
        return err_json(StatusCode::BAD_REQUEST, "请选择海报图片");
    }
    let ext = match logo_ext_from_magic(&data) {
        Some(e) => e,
        None => return err_json(StatusCode::BAD_REQUEST, "仅支持 JPG / PNG / WEBP 图片"),
    };
    let dir = st.cfg.data.join("posters");
    let _ = fs::create_dir_all(&dir);
    let dest = dir.join(format!("{id}.{ext}"));
    for e in ["jpg", "png", "webp"] {
        let p = dir.join(format!("{id}.{e}"));
        if p != dest {
            let _ = fs::remove_file(&p);
        }
    }
    if let Err(e) = tokio::fs::write(&dest, &data).await {
        return err_json(StatusCode::INTERNAL_SERVER_ERROR, &format!("保存海报失败: {e}"));
    }
    let now = now_secs();
    {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let _ = db.execute(
            "UPDATE videos SET poster_path=?2, poster_ver=?3 WHERE id=?1",
            params![id, dest.to_string_lossy().to_string(), now],
        );
    }
    audit_log(
        &st,
        &ci.0,
        "admin",
        "admin",
        "修改视频海报",
        &vtitle,
        &format!("上传自定义海报（{}）· {id}", fmt_bytes(data.len() as i64)),
    );
    Json(json!({ "ok": true, "poster_url": format!("/api/videos/{id}/poster?v={now}") })).into_response()
}

async fn admin_video_poster_delete(
    State(st): State<AppState>,
    Extension(ci): Extension<ClientIp>,
    Path(id): Path<String>,
) -> Response {
    let row: Option<(String, String)> = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        db.query_row(
            "SELECT title, poster_path FROM videos WHERE id=?1",
            params![id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .ok()
    };
    let (vtitle, ppath) = match row {
        Some(x) => x,
        None => return err_json(StatusCode::NOT_FOUND, "视频不存在"),
    };
    let dir = st.cfg.data.join("posters");
    if !ppath.is_empty() && FsPath::new(&ppath).starts_with(&dir) {
        let _ = fs::remove_file(&ppath);
    }
    for e in ["jpg", "png", "webp"] {
        let _ = fs::remove_file(dir.join(format!("{id}.{e}")));
    }
    let now = now_secs();
    {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let _ = db.execute(
            "UPDATE videos SET poster_path='', poster_ver=?2 WHERE id=?1",
            params![id, now],
        );
    }
    audit_log(&st, &ci.0, "admin", "admin", "修改视频海报", &vtitle, &format!("移除海报 · {id}"));
    Json(json!({ "ok": true })).into_response()
}

#[derive(Deserialize)]
struct VideoMetaBody {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    year: Option<i64>,
    #[serde(default)]
    tags: Option<Value>,
    #[serde(default)]
    series: Option<String>,
    #[serde(default)]
    season: Option<i64>,
    #[serde(default)]
    episode: Option<i64>,
    #[serde(default)]
    director: Option<String>,
    #[serde(default)]
    actors: Option<Value>,
    #[serde(default)]
    rating: Option<f64>,
}

/// 演职员名单规范化：按中英文逗号/分号拆分、去空去重，最多 30 人、每人最多 40 字
fn norm_names(raw: &str) -> Vec<String> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut out: Vec<String> = Vec::new();
    for part in raw.split(|c| c == ',' || c == '，' || c == ';' || c == '；') {
        let s: String = part.trim().chars().take(40).collect();
        if !s.is_empty() && seen.insert(s.clone()) {
            out.push(s);
            if out.len() >= 30 {
                break;
            }
        }
    }
    out
}

async fn admin_video_meta(
    State(st): State<AppState>,
    Extension(ci): Extension<ClientIp>,
    Path(id): Path<String>,
    Json(b): Json<VideoMetaBody>,
) -> Response {
    let cur: Option<(String, String, i64, i64, String, String, Option<f64>)> = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        db.query_row(
            "SELECT title, COALESCE(series,''), COALESCE(season,0), COALESCE(episode,0), COALESCE(director,''), COALESCE(actors,''), rating FROM videos WHERE id=?1",
            params![id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)),
        )
        .ok()
    };
    let (cur_title, c_series, c_season, c_episode, c_director, c_actors, c_rating) = match cur {
        Some(x) => x,
        None => return err_json(StatusCode::NOT_FOUND, "视频不存在"),
    };
    let new_title = match &b.title {
        Some(t) => {
            let t = t.trim().to_string();
            if t.is_empty() || char_len(&t) > 120 {
                return err_json(StatusCode::BAD_REQUEST, "标题需为 1–120 字");
            }
            t
        }
        None => cur_title.clone(),
    };
    let desc = b.description.unwrap_or_default().trim().to_string();
    if char_len(&desc) > 2000 {
        return err_json(StatusCode::BAD_REQUEST, "简介最多 2000 字");
    }
    let year: Option<i64> = match b.year {
        Some(0) | None => None,
        Some(y) if (1900..=2100).contains(&y) => Some(y),
        Some(_) => return err_json(StatusCode::BAD_REQUEST, "年份需在 1900–2100 之间（留空清除）"),
    };
    let tags_csv = match &b.tags {
        Some(Value::String(s)) => norm_tags(s).join(","),
        Some(Value::Array(arr)) => {
            let raw: Vec<String> = arr
                .iter()
                .filter_map(|x| x.as_str().map(|s| s.to_string()))
                .collect();
            norm_tags(&raw.join(",")).join(",")
        }
        _ => String::new(),
    };
    // 系列 / 季 / 集 / 导演 / 演员 / 评分：未传字段保持原值
    let series = match &b.series {
        Some(s) => {
            let s = s.trim().to_string();
            if char_len(&s) > 80 {
                return err_json(StatusCode::BAD_REQUEST, "系列名称最多 80 字");
            }
            s
        }
        None => c_series,
    };
    let season: Option<i64> = match b.season {
        Some(v) if v <= 0 => None,
        Some(v) if v <= 999 => Some(v),
        Some(_) => return err_json(StatusCode::BAD_REQUEST, "季需在 1–999（0 表示清除）"),
        None => if c_season > 0 { Some(c_season) } else { None },
    };
    let episode: Option<i64> = match b.episode {
        Some(v) if v <= 0 => None,
        Some(v) if v <= 999 => Some(v),
        Some(_) => return err_json(StatusCode::BAD_REQUEST, "集需在 1–999（0 表示清除）"),
        None => if c_episode > 0 { Some(c_episode) } else { None },
    };
    let director = match &b.director {
        Some(s) => {
            let s = s.trim().to_string();
            if char_len(&s) > 120 {
                return err_json(StatusCode::BAD_REQUEST, "导演最多 120 字");
            }
            s
        }
        None => c_director,
    };
    let actors_csv = match &b.actors {
        Some(Value::String(s)) => norm_names(s).join(","),
        Some(Value::Array(arr)) => {
            let raw: Vec<String> = arr
                .iter()
                .filter_map(|x| x.as_str().map(|s| s.to_string()))
                .collect();
            norm_names(&raw.join(",")).join(",")
        }
        _ => c_actors,
    };
    let rating: Option<f64> = match b.rating {
        Some(r) => {
            if !r.is_finite() || !(0.0..=10.0).contains(&r) {
                return err_json(StatusCode::BAD_REQUEST, "评分需在 0–10 之间（0 清除）");
            }
            if r <= 0.0 {
                None
            } else {
                Some((r * 10.0).round() / 10.0)
            }
        }
        None => c_rating,
    };
    {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let _ = db.execute(
            "UPDATE videos SET title=?2, title_custom=CASE WHEN ?6=1 THEN 1 ELSE title_custom END, description=?3, tags=?4, year=?5,
                series=?7, season=?8, episode=?9, director=?10, actors=?11, rating=?12 WHERE id=?1",
            params![
                id,
                new_title,
                desc,
                tags_csv,
                year,
                if b.title.is_some() { 1i64 } else { 0i64 },
                series,
                season,
                episode,
                director,
                actors_csv,
                rating
            ],
        );
    }
    audit_log(
        &st,
        &ci.0,
        "admin",
        "admin",
        "修改视频信息",
        &new_title,
        &format!(
            "简介 {} 字；标签 {}；年份 {}；系列 {}{}；导演 {}；演员 {}；评分 {} · {id}",
            char_len(&desc),
            if tags_csv.is_empty() { "无".into() } else { tags_csv.clone() },
            year.map(|y| y.to_string()).unwrap_or_else(|| "无".into()),
            if series.is_empty() { "无".into() } else { series.clone() },
            match (season, episode) {
                (Some(s), Some(e)) => format!(" S{s}E{e}"),
                (Some(s), None) => format!(" S{s}"),
                (None, Some(e)) => format!(" E{e}"),
                _ => String::new(),
            },
            if director.is_empty() { "无".into() } else { director.clone() },
            if actors_csv.is_empty() { "无".into() } else { actors_csv.clone() },
            rating.map(|r| format!("{r:.1}")).unwrap_or_else(|| "无".into())
        ),
    );
    Json(json!({ "ok": true })).into_response()
}

async fn api_video_favorite(
    State(st): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
) -> Response {
    let uid = actor.user_id().unwrap_or(0);
    let gid: Option<Option<i64>> = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        db.query_row("SELECT group_id FROM videos WHERE id=?1", params![id], |r| r.get::<_, Option<i64>>(0))
            .ok()
    };
    let gid = match gid {
        Some(g) => g,
        None => return err_json(StatusCode::NOT_FOUND, "视频不存在"),
    };
    if !can_view_video(&st, &actor, gid) {
        return err_json(StatusCode::NOT_FOUND, "视频不存在");
    }
    let favorite = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let exists: bool = db
            .query_row(
                "SELECT 1 FROM favorites WHERE user_id=?1 AND video_id=?2",
                params![uid, id],
                |_| Ok(true),
            )
            .unwrap_or(false);
        if exists {
            let _ = db.execute(
                "DELETE FROM favorites WHERE user_id=?1 AND video_id=?2",
                params![uid, id],
            );
            false
        } else {
            let _ = db.execute(
                "INSERT OR IGNORE INTO favorites(user_id, video_id, created_at) VALUES(?1,?2,?3)",
                params![uid, id, now_secs()],
            );
            true
        }
    };
    Json(json!({ "ok": true, "favorite": favorite })).into_response()
}

// ───────────────────────────── 在线元数据匹配（TMDB / Bangumi，经直连或代理/中转） ─────────────────────────────

#[derive(Clone, Default)]
struct MatchJob {
    running: bool,
    total: usize,
    done: usize,
    matched: usize,
    skipped: usize,
    failed: usize,
    started_at: i64,
    message: String,
}

#[derive(Clone)]
struct MetaSettings {
    source: String,
    tmdb_key: String,
    bgm_token: String,
    proxy: String,
    lang: String,
    tmdb_base: String,
    img_base: String,
    bgm_base: String,
}

fn meta_settings(db: &Connection) -> MetaSettings {
    let raw = |k: &str| setting_get(db, k).unwrap_or_default();
    let src = raw("meta_source").trim().to_lowercase();
    let lang = {
        let l = raw("meta_lang").trim().to_string();
        if l.is_empty() { "zh-CN".to_string() } else { l }
    };
    let base = |k: &str, d: &str| {
        let v = raw(k).trim().trim_end_matches('/').to_string();
        if v.is_empty() { d.to_string() } else { v }
    };
    MetaSettings {
        source: if src == "tmdb" || src == "bangumi" { src } else { String::new() },
        tmdb_key: raw("meta_tmdb_key").trim().to_string(),
        bgm_token: raw("meta_bgm_token").trim().to_string(),
        proxy: raw("meta_proxy").trim().to_string(),
        lang,
        tmdb_base: base("meta_tmdb_base", "https://api.themoviedb.org/3"),
        img_base: base("meta_img_base", "https://image.tmdb.org/t/p"),
        bgm_base: base("meta_bgm_base", "https://api.bgm.tv"),
    }
}

fn url_enc(s: &str) -> String {
    let mut out = String::new();
    for &b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

const META_UA: &str = "VideoHub/0.1 (self-hosted video library metadata matcher)";

fn curl_fetch(url: &str, ms: &MetaSettings, extra_headers: &[(&str, &str)]) -> Result<Vec<u8>, String> {
    let mut cmd = std::process::Command::new("curl");
    cmd.args(["-sS", "--max-time", "20", "-L"]);
    if !ms.proxy.is_empty() {
        cmd.arg("-x").arg(&ms.proxy);
    }
    cmd.arg("-A").arg(META_UA);
    for (k, v) in extra_headers {
        cmd.arg("-H").arg(format!("{k}: {v}"));
    }
    cmd.arg(url);
    let out = cmd.output().map_err(|e| format!("无法执行 curl: {e}"))?;
    if !out.status.success() {
        let e = String::from_utf8_lossy(&out.stderr);
        return Err(format!("请求失败：{}", e.chars().take(160).collect::<String>().trim()));
    }
    Ok(out.stdout)
}

/// 从视频标题/文件名推导搜索片名（去扩展名、分辨率/编码/来源等噪声词，提取年份提示）
fn derive_search_query(title: &str) -> (String, Option<i64>) {
    let mut year: Option<i64> = None;
    let mut words: Vec<String> = Vec::new();
    let mut cur = String::new();
    let flush = |cur: &mut String, words: &mut Vec<String>, year: &mut Option<i64>| {
        if cur.is_empty() {
            return;
        }
        let tok = std::mem::take(cur);
        let low = tok.to_lowercase();
        if tok.len() == 4 && tok.chars().all(|c| c.is_ascii_digit()) {
            if let Ok(y) = tok.parse::<i64>() {
                if (1900..=2100).contains(&y) {
                    if year.is_none() {
                        *year = Some(y);
                    }
                    return;
                }
            }
        }
        let noisy = matches!(
            low.as_str(),
            "480p" | "540p" | "720p" | "1080p" | "1440p" | "2160p" | "4k" | "8k" | "x264" | "x265"
                | "h264" | "h265" | "hevc" | "av1" | "aac" | "ac3" | "dts" | "flac" | "bluray"
                | "blu-ray" | "web-dl" | "webdl" | "webrip" | "hdrip" | "dvdrip" | "hdtv" | "remux"
                | "hdr" | "sdr" | "10bit" | "8bit" | "chs" | "cht" | "eng" | "sub" | "mp4" | "mkv"
                | "webm" | "mov" | "avi" | "ts" | "中字" | "双语" | "国语" | "粤语" | "高清" | "蓝光"
                | "完整版" | "无删减" | "官方" | "字幕"
        ) || (low.len() >= 3
            && low.len() <= 5
            && low.starts_with('s')
            && low.contains('e')
            && low.chars().skip(1).all(|c| c.is_ascii_digit() || c == 'e'))
            || (low.len() >= 2
                && low.len() <= 4
                && low.starts_with('e')
                && low.chars().skip(1).all(|c| c.is_ascii_digit()))
            || (low.chars().all(|c| c.is_ascii_digit()) && low != "4k" && low != "8k");
        if !noisy && !low.is_empty() {
            words.push(tok);
        }
    };
    for ch in title.chars() {
        if ch.is_alphanumeric() {
            cur.push(ch);
        } else {
            flush(&mut cur, &mut words, &mut year);
        }
    }
    flush(&mut cur, &mut words, &mut year);
    if words.is_empty() {
        return (title.trim().to_string(), year);
    }
    (words.join(" "), year)
}

fn norm_title_key(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

fn score_candidate(qnorm: &str, qyear: Option<i64>, c: &Value) -> i32 {
    let gt = |k: &str| c.get(k).and_then(|x| x.as_str()).unwrap_or("");
    let t = norm_title_key(gt("title"));
    let ot = norm_title_key(gt("original_title"));
    let mut score = 0;
    if !qnorm.is_empty() {
        if t == *qnorm {
            score += 60;
        } else if !t.is_empty() && (t.contains(qnorm) || qnorm.contains(t.as_str())) {
            score += 35;
        }
        if ot == *qnorm {
            score += 50;
        } else if !ot.is_empty() && (ot.contains(qnorm) || qnorm.contains(ot.as_str())) {
            score += 30;
        }
    }
    if let Some(y) = qyear {
        if let Some(cy) = c.get("year").and_then(|x| x.as_i64()) {
            if cy == y {
                score += 30;
            } else if (cy - y).abs() <= 1 {
                score += 10;
            } else {
                score -= 15;
            }
        }
    }
    score
}

fn meta_candidate_json(
    ms: &MetaSettings,
    source: &str,
    id: i64,
    media_type: &str,
    title: &str,
    original_title: &str,
    year: Option<i64>,
    overview: &str,
    poster_url: Option<String>,
) -> Value {
    let preview = match &poster_url {
        Some(u) if poster_url_allowed(ms, u) => Some(format!("/api/admin/meta/poster?u={}", url_enc(u))),
        _ => None,
    };
    json!({
        "source": source, "id": id, "media_type": media_type,
        "title": title, "original_title": original_title, "year": year,
        "overview": overview.chars().take(600).collect::<String>(),
        "poster_url": poster_url,
        "poster_preview": preview,
    })
}

fn year_from_date(date: &str) -> Option<i64> {
    date.get(0..4)
        .and_then(|s| s.parse::<i64>().ok())
        .filter(|y| (1900..=2100).contains(y))
}

fn meta_candidates_search(ms: &MetaSettings, query: &str) -> Result<Vec<Value>, String> {
    match ms.source.as_str() {
        "tmdb" => {
            if ms.tmdb_key.is_empty() {
                return Err("未配置 TMDB API Key".into());
            }
            let url = format!(
                "{}/search/multi?api_key={}&language={}&query={}&page=1&include_adult=false",
                ms.tmdb_base,
                url_enc(&ms.tmdb_key),
                url_enc(&ms.lang),
                url_enc(query)
            );
            let bytes = curl_fetch(&url, ms, &[])?;
            let v: Value = serde_json::from_slice(&bytes).map_err(|_| {
                format!("TMDB 响应解析失败：{}", String::from_utf8_lossy(&bytes).chars().take(120).collect::<String>())
            })?;
            if let Some(msg) = v.get("status_message").and_then(|x| x.as_str()) {
                return Err(format!("TMDB 返回错误：{msg}"));
            }
            let mut out: Vec<Value> = Vec::new();
            if let Some(arr) = v.get("results").and_then(|x| x.as_array()) {
                for it in arr {
                    let mt = it.get("media_type").and_then(|x| x.as_str()).unwrap_or("");
                    if mt != "movie" && mt != "tv" {
                        continue;
                    }
                    let title = it
                        .get("title")
                        .or_else(|| it.get("name"))
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .to_string();
                    if title.is_empty() {
                        continue;
                    }
                    let orig = it
                        .get("original_title")
                        .or_else(|| it.get("original_name"))
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .to_string();
                    let date = it
                        .get("release_date")
                        .or_else(|| it.get("first_air_date"))
                        .and_then(|x| x.as_str())
                        .unwrap_or("");
                    let year = year_from_date(date);
                    let overview = it.get("overview").and_then(|x| x.as_str()).unwrap_or("");
                    let pp = it.get("poster_path").and_then(|x| x.as_str()).unwrap_or("");
                    let poster = if pp.is_empty() {
                        None
                    } else {
                        Some(format!("{}/w342{}", ms.img_base, pp))
                    };
                    out.push(meta_candidate_json(
                        ms,
                        "tmdb",
                        it.get("id").and_then(|x| x.as_i64()).unwrap_or(0),
                        mt,
                        &title,
                        &orig,
                        year,
                        overview,
                        poster,
                    ));
                    if out.len() >= 8 {
                        break;
                    }
                }
            }
            if out.is_empty() {
                return Err("未找到匹配结果".into());
            }
            Ok(out)
        }
        "bangumi" => {
            let url = format!(
                "{}/search/subject/{}?type=2&responseGroup=large&max_results=8",
                ms.bgm_base,
                url_enc(query)
            );
            let bytes = curl_fetch(&url, ms, &[])?;
            let v: Value = serde_json::from_slice(&bytes).map_err(|_| {
                format!("Bangumi 响应解析失败：{}", String::from_utf8_lossy(&bytes).chars().take(120).collect::<String>())
            })?;
            let mut out: Vec<Value> = Vec::new();
            if let Some(arr) = v.get("list").and_then(|x| x.as_array()) {
                for it in arr {
                    let name = it.get("name").and_then(|x| x.as_str()).unwrap_or("");
                    let name_cn = it.get("name_cn").and_then(|x| x.as_str()).unwrap_or("");
                    let title = if !name_cn.is_empty() { name_cn } else { name };
                    if title.is_empty() {
                        continue;
                    }
                    let date = it.get("air_date").and_then(|x| x.as_str()).unwrap_or("");
                    let year = year_from_date(date);
                    let overview = it.get("summary").and_then(|x| x.as_str()).unwrap_or("");
                    let poster = it
                        .get("images")
                        .and_then(|im| {
                            im.get("common")
                                .or_else(|| im.get("medium"))
                                .or_else(|| im.get("large"))
                                .or_else(|| im.get("small"))
                        })
                        .and_then(|x| x.as_str())
                        .filter(|s| s.starts_with("http"))
                        .map(|s| s.to_string());
                    out.push(meta_candidate_json(
                        ms,
                        "bangumi",
                        it.get("id").and_then(|x| x.as_i64()).unwrap_or(0),
                        "anime",
                        title,
                        name,
                        year,
                        overview,
                        poster,
                    ));
                    if out.len() >= 8 {
                        break;
                    }
                }
            }
            if out.is_empty() {
                return Err("未找到匹配结果".into());
            }
            Ok(out)
        }
        _ => Err("未配置在线元数据源（后台 站点设置 → 在线元数据匹配）".into()),
    }
}

/// 取候选详情：{title, year, overview, tags:[..], poster_url}
fn meta_candidate_detail(ms: &MetaSettings, source: &str, id: i64, media_type: &str) -> Result<Value, String> {
    match source {
        "tmdb" => {
            let mt = if media_type == "tv" { "tv" } else { "movie" };
            let url = format!(
                "{}/{}/{}?api_key={}&language={}",
                ms.tmdb_base,
                mt,
                id,
                url_enc(&ms.tmdb_key),
                url_enc(&ms.lang)
            );
            let bytes = curl_fetch(&url, ms, &[])?;
            let v: Value = serde_json::from_slice(&bytes)
                .map_err(|_| "TMDB 详情解析失败".to_string())?;
            if let Some(msg) = v.get("status_message").and_then(|x| x.as_str()) {
                return Err(format!("TMDB 返回错误：{msg}"));
            }
            let title = v
                .get("title")
                .or_else(|| v.get("name"))
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            let date = v
                .get("release_date")
                .or_else(|| v.get("first_air_date"))
                .and_then(|x| x.as_str())
                .unwrap_or("");
            let genres: Vec<String> = v
                .get("genres")
                .and_then(|x| x.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|g| g.get("name").and_then(|n| n.as_str()).map(|s| s.to_string()))
                        .collect()
                })
                .unwrap_or_default();
            let pp = v.get("poster_path").and_then(|x| x.as_str()).unwrap_or("");
            let poster = if pp.is_empty() {
                None
            } else {
                Some(format!("{}/w342{}", ms.img_base, pp))
            };
            Ok(json!({
                "title": title, "year": year_from_date(date),
                "overview": v.get("overview").and_then(|x| x.as_str()).unwrap_or(""),
                "tags": genres, "poster_url": poster
            }))
        }
        "bangumi" => {
            let url = format!("{}/v0/subjects/{}", ms.bgm_base, id);
            let auth = format!("Bearer {}", ms.bgm_token);
            let mut headers: Vec<(&str, &str)> = Vec::new();
            if !ms.bgm_token.is_empty() {
                headers.push(("Authorization", &auth));
            }
            let bytes = curl_fetch(&url, ms, &headers)?;
            let v: Value = serde_json::from_slice(&bytes)
                .map_err(|_| "Bangumi 详情解析失败".to_string())?;
            let name = v.get("name").and_then(|x| x.as_str()).unwrap_or("");
            let name_cn = v.get("name_cn").and_then(|x| x.as_str()).unwrap_or("");
            let title = if !name_cn.is_empty() { name_cn } else { name };
            let date = v.get("date").and_then(|x| x.as_str()).unwrap_or("");
            let mut tags: Vec<String> = Vec::new();
            if let Some(arr) = v.get("tags").and_then(|x| x.as_array()) {
                for t in arr {
                    if let Some(n) = t.get("name").and_then(|x| x.as_str()) {
                        if !n.is_empty() && !tags.iter().any(|x| x == n) {
                            tags.push(n.to_string());
                        }
                    }
                    if tags.len() >= 6 {
                        break;
                    }
                }
            }
            let poster = v
                .get("images")
                .and_then(|im| {
                    im.get("common")
                        .or_else(|| im.get("large"))
                        .or_else(|| im.get("medium"))
                        .or_else(|| im.get("small"))
                })
                .and_then(|x| x.as_str())
                .filter(|s| s.starts_with("http"))
                .map(|s| s.to_string());
            Ok(json!({
                "title": title, "year": year_from_date(date),
                "overview": v.get("summary").and_then(|x| x.as_str()).unwrap_or(""),
                "tags": tags, "poster_url": poster
            }))
        }
        _ => Err("不支持的数据源".into()),
    }
}

fn poster_url_allowed(ms: &MetaSettings, url: &str) -> bool {
    let u = url.trim();
    if !(u.starts_with("http://") || u.starts_with("https://")) {
        return false;
    }
    let host = u
        .splitn(2, "://")
        .nth(1)
        .unwrap_or("")
        .split('/')
        .next()
        .unwrap_or("")
        .to_lowercase();
    if host.is_empty() {
        return false;
    }
    let mut allow: Vec<String> = vec![
        "image.tmdb.org".into(),
        "lain.bgm.tv".into(),
        "api.bgm.tv".into(),
        "bgm.tv".into(),
    ];
    for base in [&ms.img_base, &ms.bgm_base] {
        let h = base
            .splitn(2, "://")
            .nth(1)
            .unwrap_or("")
            .split('/')
            .next()
            .unwrap_or("")
            .to_lowercase();
        if !h.is_empty() {
            allow.push(h);
        }
    }
    allow.iter().any(|a| a == &host)
}

/// 下载远程海报并存入 data/posters/<vid>.<ext>，返回 poster_url
async fn download_poster_to_store(st: &AppState, ms: &MetaSettings, vid: &str, url: &str) -> Result<String, String> {
    if !poster_url_allowed(ms, url) {
        return Err("海报地址不在允许的域名内".into());
    }
    let ms2 = ms.clone();
    let u = url.to_string();
    let bytes = tokio::task::spawn_blocking(move || curl_fetch(&u, &ms2, &[]))
        .await
        .unwrap_or_else(|e| Err(e.to_string()))?;
    let ext = match logo_ext_from_magic(&bytes) {
        Some(e) => e,
        None => return Err("下载到的海报不是图片".into()),
    };
    let dir = st.cfg.data.join("posters");
    let _ = fs::create_dir_all(&dir);
    let dest = dir.join(format!("{vid}.{ext}"));
    for e in ["jpg", "png", "webp"] {
        let p = dir.join(format!("{vid}.{e}"));
        if p != dest {
            let _ = fs::remove_file(&p);
        }
    }
    tokio::fs::write(&dest, &bytes)
        .await
        .map_err(|e| format!("保存海报失败: {e}"))?;
    let now = now_secs();
    {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let _ = db.execute(
            "UPDATE videos SET poster_path=?2, poster_ver=?3 WHERE id=?1",
            params![vid, dest.to_string_lossy().to_string(), now],
        );
    }
    Ok(format!("/api/videos/{vid}/poster?v={now}"))
}

/// 应用候选：只填空缺字段（简介/标签/年份），无海报时下载；返回 (applied json, 候选标题)
async fn apply_meta_candidate(
    st: &AppState,
    ms: &MetaSettings,
    vid: &str,
    source: &str,
    id: i64,
    media_type: &str,
) -> Result<(Value, String), String> {
    let detail = meta_candidate_detail(ms, source, id, media_type)?;
    let ctitle = detail.get("title").and_then(|x| x.as_str()).unwrap_or("").to_string();
    let overview: String = detail
        .get("overview")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .trim()
        .chars()
        .take(2000)
        .collect();
    let year = detail.get("year").and_then(|x| x.as_i64());
    let tags: Vec<String> = detail
        .get("tags")
        .and_then(|x| x.as_array())
        .map(|a| a.iter().filter_map(|t| t.as_str().map(|s| s.to_string())).collect())
        .unwrap_or_default();
    let tags_csv = norm_tags(&tags.join(",")).join(",");
    let poster = detail.get("poster_url").and_then(|x| x.as_str()).map(|s| s.to_string());
    let cur: Option<(String, String, Option<i64>, String)> = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        db.query_row(
            "SELECT description, tags, year, poster_path FROM videos WHERE id=?1",
            params![vid],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .ok()
    };
    let (cur_desc, cur_tags, cur_year, cur_poster) = match cur {
        Some(x) => x,
        None => return Err("视频不存在".into()),
    };
    let set_desc = cur_desc.is_empty() && !overview.is_empty();
    let set_tags = cur_tags.is_empty() && !tags_csv.is_empty();
    let set_year = cur_year.is_none() && year.is_some();
    {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let _ = db.execute(
            "UPDATE videos SET description=CASE WHEN description='' THEN ?2 ELSE description END, tags=CASE WHEN tags='' THEN ?3 ELSE tags END, year=COALESCE(year, ?4) WHERE id=?1",
            params![vid, overview, tags_csv, year],
        );
    }
    let mut poster_url: Option<String> = None;
    if cur_poster.is_empty() {
        if let Some(pu) = poster {
            if let Ok(purl) = download_poster_to_store(st, ms, vid, &pu).await {
                poster_url = Some(purl);
            }
        }
    }
    let applied = json!({
        "description": set_desc, "tags": set_tags, "year": set_year, "poster": poster_url.is_some(),
        "title": ctitle, "year_value": year
    });
    Ok((applied, ctitle))
}

async fn admin_meta_settings_get(State(st): State<AppState>) -> Json<Value> {
    let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
    let ms = meta_settings(&db);
    Json(json!({
        "source": ms.source, "lang": ms.lang, "proxy": ms.proxy,
        "tmdb_base": ms.tmdb_base, "img_base": ms.img_base, "bgm_base": ms.bgm_base,
        "tmdb_key_set": !ms.tmdb_key.is_empty(), "bangumi_token_set": !ms.bgm_token.is_empty(),
    }))
}

#[derive(Deserialize)]
struct MetaSettingsBody {
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    lang: Option<String>,
    #[serde(default)]
    proxy: Option<String>,
    #[serde(default)]
    tmdb_base: Option<String>,
    #[serde(default)]
    img_base: Option<String>,
    #[serde(default)]
    bgm_base: Option<String>,
    #[serde(default)]
    tmdb_key: Option<String>,
    #[serde(default)]
    bangumi_token: Option<String>,
}

async fn admin_meta_settings_put(
    State(st): State<AppState>,
    Extension(ci): Extension<ClientIp>,
    Json(b): Json<MetaSettingsBody>,
) -> Response {
    let cur = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        meta_settings(&db)
    };
    let source = match b.source {
        Some(s) => s.trim().to_lowercase(),
        None => cur.source.clone(),
    };
    if !matches!(source.as_str(), "" | "tmdb" | "bangumi") {
        return err_json(StatusCode::BAD_REQUEST, "数据源仅支持 tmdb / bangumi / 空（关闭）");
    }
    let tmdb_key = match b.tmdb_key {
        Some(k) => k.trim().to_string(),
        None => cur.tmdb_key.clone(),
    };
    let bgm_token = match b.bangumi_token {
        Some(k) => k.trim().to_string(),
        None => cur.bgm_token.clone(),
    };
    let lang = match b.lang {
        Some(l) => {
            let l = l.trim().to_string();
            if l.is_empty() {
                cur.lang.clone()
            } else if l.chars().count() > 12
                || !l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            {
                return err_json(StatusCode::BAD_REQUEST, "语言代码格式不合法（如 zh-CN / en-US）");
            } else {
                l
            }
        }
        None => cur.lang.clone(),
    };
    let proxy = match b.proxy {
        Some(p) => {
            let p = p.trim().to_string();
            if !p.is_empty()
                && !(p.starts_with("http://")
                    || p.starts_with("https://")
                    || p.starts_with("socks5://")
                    || p.starts_with("socks5h://")
                    || p.starts_with("socks4://"))
            {
                return err_json(
                    StatusCode::BAD_REQUEST,
                    "代理地址需以 http:// 或 socks5:// 开头（留空表示直连）",
                );
            }
            p
        }
        None => cur.proxy.clone(),
    };
    let ok_base = |v: &str| v.is_empty() || v.starts_with("http://") || v.starts_with("https://");
    let norm_base = |o: Option<String>, cur_v: &str| -> String {
        match o {
            Some(v) => {
                let v = v.trim().trim_end_matches('/').to_string();
                if v.is_empty() { String::new() } else { v }
            }
            None => cur_v.to_string(),
        }
    };
    let tmdb_base = norm_base(b.tmdb_base, &cur.tmdb_base);
    let img_base = norm_base(b.img_base, &cur.img_base);
    let bgm_base = norm_base(b.bgm_base, &cur.bgm_base);
    // 注意：留空表示“恢复默认”，内部比较用默认值再校验
    let eff_tmdb = if tmdb_base.is_empty() { "https://api.themoviedb.org/3".to_string() } else { tmdb_base.clone() };
    let eff_img = if img_base.is_empty() { "https://image.tmdb.org/t/p".to_string() } else { img_base.clone() };
    let eff_bgm = if bgm_base.is_empty() { "https://api.bgm.tv".to_string() } else { bgm_base.clone() };
    if !ok_base(&eff_tmdb) || !ok_base(&eff_img) || !ok_base(&eff_bgm) {
        return err_json(StatusCode::BAD_REQUEST, "API/图片基址需以 http:// 或 https:// 开头（留空恢复默认）");
    }
    if source == "tmdb" && tmdb_key.is_empty() {
        return err_json(StatusCode::BAD_REQUEST, "使用 TMDB 需填写 API Key");
    }
    {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        for (k, v) in [
            ("meta_source", source.as_str()),
            ("meta_tmdb_key", tmdb_key.as_str()),
            ("meta_bangumi_token", bgm_token.as_str()),
            ("meta_proxy", proxy.as_str()),
            ("meta_lang", lang.as_str()),
            ("meta_tmdb_base", tmdb_base.as_str()),
            ("meta_img_base", img_base.as_str()),
            ("meta_bgm_base", bgm_base.as_str()),
        ] {
            let _ = setting_set(&db, k, v);
        }
    }
    let label = match source.as_str() {
        "tmdb" => "TMDB",
        "bangumi" => "Bangumi",
        _ => "关闭",
    };
    audit_log(
        &st,
        &ci.0,
        "admin",
        "admin",
        "修改元数据设置",
        label,
        &format!(
            "数据源：{label}；代理：{}；语言：{lang}；TMDB Key：{}；Bangumi Token：{}",
            if proxy.is_empty() { "直连".to_string() } else { proxy.clone() },
            if tmdb_key.is_empty() { "无" } else { "已配置" },
            if bgm_token.is_empty() { "无" } else { "已配置" }
        ),
    );
    Json(json!({
        "ok": true, "source": source, "lang": lang, "proxy": proxy,
        "tmdb_base": eff_tmdb, "img_base": eff_img, "bgm_base": eff_bgm,
        "tmdb_key_set": !tmdb_key.is_empty(), "bangumi_token_set": !bgm_token.is_empty(),
    }))
    .into_response()
}

async fn admin_meta_settings_test(State(st): State<AppState>) -> Response {
    let ms = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        meta_settings(&db)
    };
    if ms.source.is_empty() {
        return err_json(StatusCode::BAD_REQUEST, "请先选择并保存数据源（TMDB / Bangumi）");
    }
    let label = match ms.source.as_str() {
        "tmdb" => "TMDB",
        "bangumi" => "Bangumi",
        _ => "未知",
    };
    let ms2 = ms.clone();
    let res = tokio::task::spawn_blocking(move || {
        let q = if ms2.source == "tmdb" { "Matrix" } else { "test" };
        meta_candidates_search(&ms2, q).map(|c| c.len())
    })
    .await
    .unwrap_or_else(|e| Err(e.to_string()));
    match res {
        Ok(n) => Json(json!({ "ok": true, "message": format!("连接成功：{label} 返回 {n} 个候选结果") })).into_response(),
        Err(e) => Json(json!({ "ok": false, "message": format!("连接失败：{e}") })).into_response(),
    }
}

async fn admin_meta_poster_proxy(
    State(st): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let url = q.get("u").map(|s| s.trim().to_string()).unwrap_or_default();
    let ms = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        meta_settings(&db)
    };
    if url.is_empty() || !poster_url_allowed(&ms, &url) {
        return err_json(StatusCode::BAD_REQUEST, "不支持的图片地址");
    }
    let ms2 = ms.clone();
    let res = tokio::task::spawn_blocking(move || curl_fetch(&url, &ms2, &[]))
        .await
        .unwrap_or_else(|e| Err(e.to_string()));
    match res {
        Ok(bytes) if !bytes.is_empty() => {
            let ct = match logo_ext_from_magic(&bytes) {
                Some(e) => image_mime_for_ext(e),
                None => "image/jpeg",
            };
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, ct)
                .header(header::CACHE_CONTROL, "private, max-age=86400")
                .body(Body::from(bytes))
                .unwrap()
        }
        Ok(_) => err_json(StatusCode::BAD_GATEWAY, "图片为空"),
        Err(e) => err_json(StatusCode::BAD_GATEWAY, &format!("图片获取失败：{e}")),
    }
}

#[derive(Deserialize)]
struct MatchSearchBody {
    #[serde(default)]
    query: Option<String>,
    #[serde(default)]
    year: Option<i64>,
}

async fn admin_video_match_search(
    State(st): State<AppState>,
    Path(id): Path<String>,
    Json(b): Json<MatchSearchBody>,
) -> Response {
    let vtitle: Option<String> = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        db.query_row("SELECT title FROM videos WHERE id=?1", params![id], |r| r.get(0)).ok()
    };
    let vtitle = match vtitle {
        Some(t) => t,
        None => return err_json(StatusCode::NOT_FOUND, "视频不存在"),
    };
    let ms = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        meta_settings(&db)
    };
    if ms.source.is_empty() {
        return err_json(StatusCode::BAD_REQUEST, "未配置在线元数据源，请在「站点设置 → 在线元数据匹配」设置");
    }
    let (dq, dy) = derive_search_query(&vtitle);
    let query = b
        .query
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or(dq);
    let year = b.year.or(dy);
    let ms2 = ms.clone();
    let q2 = query.clone();
    let res = tokio::task::spawn_blocking(move || meta_candidates_search(&ms2, &q2))
        .await
        .unwrap_or_else(|e| Err(e.to_string()));
    match res {
        Ok(cands) => Json(json!({
            "ok": true, "source": ms.source, "query": query, "year": year, "candidates": cands
        }))
        .into_response(),
        Err(e) => err_json(StatusCode::BAD_GATEWAY, &format!("在线搜索失败：{e}")),
    }
}

#[derive(Deserialize)]
struct MatchApplyBody {
    source: String,
    id: i64,
    #[serde(default)]
    media_type: Option<String>,
}

async fn admin_video_match_apply(
    State(st): State<AppState>,
    Extension(ci): Extension<ClientIp>,
    Path(id): Path<String>,
    Json(b): Json<MatchApplyBody>,
) -> Response {
    let vtitle: Option<String> = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        db.query_row("SELECT title FROM videos WHERE id=?1", params![id], |r| r.get(0)).ok()
    };
    let vtitle = match vtitle {
        Some(t) => t,
        None => return err_json(StatusCode::NOT_FOUND, "视频不存在"),
    };
    let ms = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        meta_settings(&db)
    };
    if ms.source.is_empty() {
        return err_json(StatusCode::BAD_REQUEST, "未配置在线元数据源");
    }
    if b.source != ms.source {
        return err_json(StatusCode::BAD_REQUEST, "候选来源与当前配置的数据源不一致，请重新搜索");
    }
    let mt = b.media_type.unwrap_or_else(|| "movie".to_string());
    match apply_meta_candidate(&st, &ms, &id, &b.source, b.id, &mt).await {
        Ok((applied, ctitle)) => {
            let yn = |k: &str| if applied.get(k).and_then(|x| x.as_bool()).unwrap_or(false) { "已填" } else { "跳过" };
            audit_log(
                &st,
                &ci.0,
                "admin",
                "admin",
                "在线匹配元数据",
                &vtitle,
                &format!(
                    "来源 {}：{} · 简介 {} / 标签 {} / 年份 {} / 海报 {}",
                    b.source.to_uppercase(),
                    ctitle,
                    yn("description"),
                    yn("tags"),
                    yn("year"),
                    yn("poster")
                ),
            );
            Json(json!({ "ok": true, "applied": applied })).into_response()
        }
        Err(e) => err_json(StatusCode::BAD_GATEWAY, &format!("匹配失败：{e}")),
    }
}

async fn admin_video_match_all(
    State(st): State<AppState>,
    Extension(ci): Extension<ClientIp>,
) -> Response {
    let ms = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        meta_settings(&db)
    };
    if ms.source.is_empty() {
        return err_json(StatusCode::BAD_REQUEST, "未配置在线元数据源，请在「站点设置 → 在线元数据匹配」设置");
    }
    {
        let job = st.match_job.lock().unwrap_or_else(|p| p.into_inner());
        if job.running {
            return err_json(StatusCode::CONFLICT, "已有批量匹配任务在运行，请稍候");
        }
    }
    let list: Vec<(String, String)> = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let mut v = Vec::new();
        if let Ok(mut stmt) = db.prepare(
            "SELECT id, title FROM videos WHERE description='' OR tags='' OR year IS NULL OR poster_path='' ORDER BY id",
        ) {
            if let Ok(iter) = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))) {
                for x in iter.flatten() {
                    v.push(x);
                }
            }
        }
        v
    };
    let total = list.len();
    if total == 0 {
        return Json(json!({ "ok": true, "nothing": true, "total": 0 })).into_response();
    }
    {
        let mut job = st.match_job.lock().unwrap_or_else(|p| p.into_inner());
        *job = MatchJob {
            running: true,
            total,
            done: 0,
            matched: 0,
            skipped: 0,
            failed: 0,
            started_at: now_secs(),
            message: "批量匹配中…".into(),
        };
    }
    let st2 = st.clone();
    let source = ms.source.clone();
    tokio::spawn(async move {
        for (vid, vtitle) in list {
            let ms2 = ms.clone();
            let t2 = vtitle.clone();
            let search = tokio::task::spawn_blocking(move || -> Result<Option<(i64, String, i32)>, String> {
                let (q, y) = derive_search_query(&t2);
                let cands = meta_candidates_search(&ms2, &q)?;
                let qn = norm_title_key(&q);
                let mut best: Option<(i32, i64, String)> = None;
                for c in &cands {
                    let sc = score_candidate(&qn, y, c);
                    if best.as_ref().map(|b| sc > b.0).unwrap_or(true) {
                        best = Some((
                            sc,
                            c.get("id").and_then(|x| x.as_i64()).unwrap_or(0),
                            c.get("media_type").and_then(|x| x.as_str()).unwrap_or("movie").to_string(),
                        ));
                    }
                }
                match best {
                    Some((sc, cid, mt)) if sc >= 60 => Ok(Some((cid, mt, sc))),
                    _ => Ok(None),
                }
            })
            .await
            .unwrap_or_else(|e| Err(e.to_string()));
            let outcome = match search {
                Ok(Some((cid, mt, _sc))) => match apply_meta_candidate(&st2, &ms, &vid, &source, cid, &mt).await {
                    Ok((ap, _)) => {
                        if ap.get("description").and_then(|x| x.as_bool()).unwrap_or(false)
                            || ap.get("tags").and_then(|x| x.as_bool()).unwrap_or(false)
                            || ap.get("year").and_then(|x| x.as_bool()).unwrap_or(false)
                            || ap.get("poster").and_then(|x| x.as_bool()).unwrap_or(false)
                        {
                            "matched"
                        } else {
                            "skipped"
                        }
                    }
                    Err(_) => "failed",
                },
                Ok(None) => "skipped",
                Err(_) => "failed",
            };
            {
                let mut job = st2.match_job.lock().unwrap_or_else(|p| p.into_inner());
                job.done += 1;
                match outcome {
                    "matched" => job.matched += 1,
                    "skipped" => job.skipped += 1,
                    _ => job.failed += 1,
                }
                job.message = format!("已完成 {}/{}", job.done, job.total);
            }
        }
        let (matched, skipped, failed, total) = {
            let mut job = st2.match_job.lock().unwrap_or_else(|p| p.into_inner());
            job.running = false;
            job.message = format!("匹配完成：共 {}，匹配 {}，跳过 {}，失败 {}", job.total, job.matched, job.skipped, job.failed);
            (job.matched, job.skipped, job.failed, job.total)
        };
        audit_log(
            &st2,
            &ci.0,
            "admin",
            "admin",
            "批量在线匹配",
            &source,
            &format!("共 {total} 个视频：匹配 {matched} / 跳过 {skipped} / 失败 {failed}"),
        );
    });
    Json(json!({ "ok": true, "started": true, "total": total })).into_response()
}

async fn admin_video_match_status(State(st): State<AppState>) -> Json<Value> {
    let job = st.match_job.lock().unwrap_or_else(|p| p.into_inner()).clone();
    Json(json!({
        "running": job.running, "total": job.total, "done": job.done,
        "matched": job.matched, "skipped": job.skipped, "failed": job.failed,
        "started_at": job.started_at, "message": job.message
    }))
}

// ───────────────────────────── 扫描入库 ─────────────────────────────

fn do_scan(st: &AppState) -> Result<Value, String> {
    let _guard = st.scan_mu.lock().unwrap_or_else(|p| p.into_inner());
    // 已就绪硬盘上的存储块也纳入扫描（rel 前缀 blk-<id>）
    let block_list: Vec<(i64, String, i64)> = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let mut v = Vec::new();
        if let Ok(mut stmt) = db.prepare(
            "SELECT b.id, b.path, b.group_id FROM storage_blocks b JOIN storage_disks d ON d.id=b.disk_id
             WHERE d.status='ready' AND b.path <> ''",
        ) {
            if let Ok(iter) = stmt.query_map([], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?))
            }) {
                for x in iter.flatten() {
                    v.push(x);
                }
            }
        }
        v
    };
    let sources: Vec<SourceRow> = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        list_source_rows(&db)
    };
    let extra: Vec<(PathBuf, String)> = {
        let mut e: Vec<(PathBuf, String)> = block_list
            .iter()
            .map(|(id, p, _)| (PathBuf::from(p), format!("blk-{id}")))
            .collect();
        for s in &sources {
            if s.enabled && s.kind == "fs" {
                if let Some(p) = s.config.get("path").and_then(|x| x.as_str()) {
                    let pb = PathBuf::from(p);
                    if pb.is_dir() {
                        e.push((pb, format!("src-{}", s.id)));
                    }
                }
            }
        }
        e
    };
    let found = scan_dirs_with(&st.cfg, &extra);
    let thumbs_dir = st.cfg.data.join("thumbs");
    let _ = fs::create_dir_all(&thumbs_dir);

    // 对象存储：逐源列出视频对象（网络调用不持 DB 锁）；失败的源保留其已有入库记录
    let mut s3_scanned: Vec<(i64, Vec<(String, i64, i64)>)> = Vec::new();
    let mut s3_failed: Vec<(i64, String)> = Vec::new();
    for s in &sources {
        if !s.enabled || s.kind != "s3" {
            continue;
        }
        match s3_cfg_from(&s.config) {
            None => s3_failed.push((s.id, "配置不完整".to_string())),
            Some(cfg) => match s3_list_all_videos(&cfg) {
                Ok(items) => s3_scanned.push((s.id, items)),
                Err(e) => s3_failed.push((s.id, e.chars().take(160).collect())),
            },
        }
    }
    {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let now = now_secs();
        for (sid, items) in &s3_scanned {
            let _ = db.execute(
                "UPDATE storage_sources SET status='ok', message=?2, updated_at=?3 WHERE id=?1",
                params![sid, format!("扫描到 {} 个视频对象", items.len()), now],
            );
        }
        for (sid, msg) in &s3_failed {
            let _ = db.execute(
                "UPDATE storage_sources SET status='error', message=?2, updated_at=?3 WHERE id=?1",
                params![sid, format!("扫描时无法列出对象：{msg}（已保留原有入库记录）"), now],
            );
        }
    }

    let (added, updated, removed, total);
    let mut probe_queue: Vec<(String, String)> = Vec::new();

    {
        let mut conn = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let existing: HashMap<String, (i64, i64)> = {
            let mut stmt = conn
                .prepare("SELECT id, size, mtime FROM videos")
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        (r.get::<_, i64>(1)?, r.get::<_, i64>(2)?),
                    ))
                })
                .map_err(|e| e.to_string())?;
            rows.flatten().collect()
        };

        let tx = conn.transaction().map_err(|e| e.to_string())?;
        let now = now_secs();
        let mut seen: HashSet<String> = HashSet::new();
        let mut a = 0usize;
        let mut u = 0usize;

        for f in &found {
            let id = video_id(&f.rel);
            seen.insert(id.clone());
            let prev = existing.get(&id);
            let subs = find_subtitles(&f.path);
            let changed = match prev {
                None => true,
                Some((sz, mt)) => *sz != f.size || *mt != f.mtime,
            };
            match prev {
                None => {
                    tx.execute(
                        "INSERT INTO videos(id, path, rel, title, ext, size, mtime, duration, width, height, probed, thumb, added_at)
                         VALUES (?1,?2,?3,?4,?5,?6,?7,NULL,NULL,NULL,0,0,?8)",
                        params![
                            id,
                            f.path.to_string_lossy().to_string(),
                            f.rel,
                            f.title,
                            f.ext,
                            f.size,
                            f.mtime,
                            now
                        ],
                    )
                    .map_err(|e| e.to_string())?;
                    a += 1;
                    probe_queue.push((id.clone(), f.path.to_string_lossy().to_string()));
                }
                Some(_) if changed => {
                    tx.execute(
                        "UPDATE videos SET path=?2, rel=?3, title=CASE WHEN title_custom=1 THEN title ELSE ?4 END, ext=?5, size=?6, mtime=?7,
                            duration=NULL, width=NULL, height=NULL, probed=0, thumb=0 WHERE id=?1",
                        params![
                            id,
                            f.path.to_string_lossy().to_string(),
                            f.rel,
                            f.title,
                            f.ext,
                            f.size,
                            f.mtime
                        ],
                    )
                    .map_err(|e| e.to_string())?;
                    let _ = fs::remove_file(thumbs_dir.join(format!("{id}.jpg")));
                    u += 1;
                    probe_queue.push((id.clone(), f.path.to_string_lossy().to_string()));
                }
                Some(_) => {
                    // 元数据未变，仅同步标题/路径
                    tx.execute(
                        "UPDATE videos SET path=?2, rel=?3, title=CASE WHEN title_custom=1 THEN title ELSE ?4 END WHERE id=?1",
                        params![id, f.path.to_string_lossy().to_string(), f.rel, f.title],
                    )
                    .map_err(|e| e.to_string())?;
                }
            }
            // 元数据补全：同名 .nfo（仅填空缺的简介/标签/年份）与同目录同名海报（未设置时自动采用）
            {
                let (nd, nt, ny) = read_nfo_meta(&f.path);
                if !nd.is_empty() || !nt.is_empty() || ny.is_some() {
                    let _ = tx.execute(
                        "UPDATE videos SET description=CASE WHEN description='' THEN ?2 ELSE description END, tags=CASE WHEN tags='' THEN ?3 ELSE tags END, year=COALESCE(year, ?4) WHERE id=?1",
                        params![id, nd, nt, ny],
                    );
                }
                if let Some(pp) = find_sidecar_poster(&f.path) {
                    let _ = tx.execute(
                        "UPDATE videos SET poster_path=?2, poster_ver=?3 WHERE id=?1 AND poster_path=''",
                        params![id, pp.to_string_lossy().to_string(), now],
                    );
                }
            }
            // 字幕每次重建（开销很小）
            tx.execute("DELETE FROM subtitles WHERE video_id=?1", params![id])
                .map_err(|e| e.to_string())?;
            for (i, s) in subs.iter().enumerate() {
                tx.execute(
                    "INSERT OR REPLACE INTO subtitles(video_id, idx, path, label, lang, ext) VALUES (?1,?2,?3,?4,?5,?6)",
                    params![id, i as i64, s.path, s.label, s.lang, s.ext],
                )
                .map_err(|e| e.to_string())?;
            }
        }

        // 存储块目录内、尚未分组的文件自动归入该块所属分组
        for (bid, bpath, bgid) in &block_list {
            let prefix = format!("{}/", bpath.trim_end_matches('/'));
            let cand: Vec<(String, String)> = {
                let mut q = match tx.prepare("SELECT id, path FROM videos WHERE group_id IS NULL") {
                    Ok(q) => q,
                    Err(_) => continue,
                };
                q.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                    .map(|it| it.flatten().collect())
                    .unwrap_or_default()
            };
            for (vid, vpath) in cand {
                if vpath.starts_with(&prefix) {
                    let _ = tx.execute(
                        "UPDATE videos SET group_id=?2 WHERE id=?1",
                        params![vid, bgid],
                    );
                    let _ = bid;
                }
            }
        }

        // 对象存储视频：按对象列表增量入库（probed=2 表示跳过 ffmpeg 探测；播放/下载按需流式代理）
        for (sid, items) in &s3_scanned {
            for (key, size, mtime) in items {
                let rel = format!("src-{sid}/{key}");
                let id = video_id(&rel);
                seen.insert(id.clone());
                let ext = FsPath::new(key)
                    .extension()
                    .map(|e| e.to_string_lossy().to_lowercase())
                    .unwrap_or_default();
                let title = video_title(key.rsplit('/').next().unwrap_or(key));
                let path = format!("s3://{sid}/{key}");
                let prev = existing.get(&id);
                let changed = match prev {
                    None => true,
                    Some((sz, mt)) => *sz != *size || *mt != *mtime,
                };
                match prev {
                    None => {
                        tx.execute(
                            "INSERT INTO videos(id, path, rel, title, ext, size, mtime, duration, width, height, probed, thumb, added_at)
                             VALUES (?1,?2,?3,?4,?5,?6,?7,NULL,NULL,NULL,2,0,?8)",
                            params![id, path, rel, title, ext, size, mtime, now],
                        )
                        .map_err(|e| e.to_string())?;
                        a += 1;
                    }
                    Some(_) if changed => {
                        tx.execute(
                        "UPDATE videos SET path=?2, rel=?3, title=CASE WHEN title_custom=1 THEN title ELSE ?4 END, ext=?5, size=?6, mtime=?7,
                            duration=NULL, width=NULL, height=NULL, probed=2, thumb=0 WHERE id=?1",
                            params![id, path, rel, title, ext, size, mtime],
                        )
                        .map_err(|e| e.to_string())?;
                        let _ = fs::remove_file(thumbs_dir.join(format!("{id}.jpg")));
                        u += 1;
                    }
                    Some(_) => {
                        tx.execute(
                            "UPDATE videos SET path=?2, rel=?3, title=CASE WHEN title_custom=1 THEN title ELSE ?4 END WHERE id=?1",
                            params![id, path, rel, title],
                        )
                        .map_err(|e| e.to_string())?;
                    }
                }
                tx.execute("DELETE FROM subtitles WHERE video_id=?1", params![id])
                    .map_err(|e| e.to_string())?;
            }
        }
        // 列对象失败的 s3 源：保留原有入库记录，避免网络抖动误删
        for (sid, _) in &s3_failed {
            let like = format!("src-{sid}/%");
            let keep: Vec<String> = {
                let mut stmt = tx
                    .prepare("SELECT id FROM videos WHERE rel LIKE ?1")
                    .map_err(|e| e.to_string())?;
                let rows = stmt
                    .query_map(params![like], |r| r.get::<_, String>(0))
                    .map_err(|e| e.to_string())?;
                rows.flatten().collect()
            };
            for id in keep {
                seen.insert(id);
            }
        }

        // 清理已不存在的
        let stale: Vec<String> = existing
            .keys()
            .filter(|id| !seen.contains(*id))
            .cloned()
            .collect();
        for id in &stale {
            tx.execute("DELETE FROM videos WHERE id=?1", params![id])
                .map_err(|e| e.to_string())?;
            tx.execute("DELETE FROM subtitles WHERE video_id=?1", params![id])
                .map_err(|e| e.to_string())?;
            tx.execute("DELETE FROM progress WHERE video_id=?1", params![id])
                .map_err(|e| e.to_string())?;
            let _ = tx.execute("DELETE FROM favorites WHERE video_id=?1", params![id]);
            let _ = fs::remove_file(thumbs_dir.join(format!("{id}.jpg")));
        }
        tx.commit().map_err(|e| e.to_string())?;
        added = a;
        updated = u;
        removed = stale.len();
        total = seen.len();

        // 从未探测过的（含本次新增/变化）
        let mut queued: HashSet<String> = probe_queue.iter().map(|(id, _)| id.clone()).collect();
        {
            let mut stmt = conn
                .prepare("SELECT id, path FROM videos WHERE probed = 0")
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                .map_err(|e| e.to_string())?;
            for (id, path) in rows.flatten() {
                if queued.insert(id.clone()) {
                    probe_queue.push((id, path));
                }
            }
        }
    }

    // 探测（不持 DB 锁，逐个更新）
    for (id, path) in probe_queue.iter().take(4000) {
        let (dur, w, h) = ffmpeg_probe(&st.cfg.ffmpeg, FsPath::new(path));
        let probed: i64 = if dur.is_some() { 1 } else { 2 };
        let conn = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let _ = conn.execute(
            "UPDATE videos SET duration=?2, width=?3, height=?4, probed=?5 WHERE id=?1",
            params![id, dur, w.map(|x| x as i64), h.map(|x| x as i64), probed],
        );
    }

    Ok(json!({
        "ok": true,
        "total": total,
        "added": added,
        "updated": updated,
        "removed": removed,
        "probed": probe_queue.len(),
        "scanned_at": now_secs(),
    }))
}

// ───────────────────────────── 字幕转换 ─────────────────────────────

fn decode_text(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(s) => s.trim_start_matches('\u{feff}').to_string(),
        Err(_) => {
            let (cow, _, _) = encoding_rs::GB18030.decode(bytes);
            cow.into_owned()
        }
    }
}

fn srt_to_vtt(input: &str) -> String {
    let mut out = String::from("WEBVTT\n\n");
    let mut lines = input.lines().peekable();
    while let Some(raw) = lines.next() {
        let l = raw.trim_end_matches('\r').trim();
        if l.is_empty() {
            out.push('\n');
            continue;
        }
        // 序号行：纯数字且下一行是时间轴
        if l.chars().all(|c| c.is_ascii_digit())
            && lines.peek().map_or(false, |n| n.contains("-->"))
        {
            continue;
        }
        if l.contains("-->") {
            out.push_str(&l.replace(',', "."));
        } else {
            out.push_str(raw.trim_end_matches('\r'));
        }
        out.push('\n');
    }
    out
}

fn ensure_vtt(input: &str) -> String {
    if input.trim_start().starts_with("WEBVTT") {
        input.to_string()
    } else {
        format!("WEBVTT\n\n{input}")
    }
}

fn ass_time(s: &str) -> String {
    // H:MM:SS.cc → 00:MM:SS.cc0
    let mut it = s.trim().split(':');
    let (h, m, rest) = (it.next(), it.next(), it.next());
    match (h, m, rest) {
        (Some(h), Some(m), Some(rest)) => {
            let (sec, cs) = rest.split_once('.').unwrap_or((rest, "0"));
            let cc = format!("{cs}000");
            let frac = &cc[..3.min(cc.len())];
            format!(
                "{:0>2}:{:0>2}:{:0>2}.{frac}",
                h.parse::<u32>().unwrap_or(0),
                m.parse::<u32>().unwrap_or(0),
                sec.parse::<u32>().unwrap_or(0)
            )
        }
        _ => s.to_string(),
    }
}

fn ass_text(t: &str) -> String {
    // 去掉 {...} 样式块
    let mut cleaned = String::with_capacity(t.len());
    let mut depth = 0i32;
    for ch in t.chars() {
        match ch {
            '{' => depth += 1,
            '}' => {
                if depth > 0 {
                    depth -= 1;
                }
            }
            _ if depth == 0 => cleaned.push(ch),
            _ => {}
        }
    }
    let cleaned = cleaned.replace("\\N", "\n").replace("\\n", "\n").replace("\\h", " ");
    // HTML 转义
    cleaned
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn ass_to_vtt(input: &str) -> String {
    let mut out = String::from("WEBVTT\n\n");
    let mut in_events = false;
    let mut fmt: Vec<String> = Vec::new();
    for raw in input.lines() {
        let l = raw.trim_end_matches('\r');
        if l.starts_with('[') {
            in_events = l.trim().eq_ignore_ascii_case("[events]");
            fmt.clear();
            continue;
        }
        if !in_events {
            continue;
        }
        if let Some(rest) = l.strip_prefix("Format:") {
            fmt = rest.split(',').map(|s| s.trim().to_ascii_lowercase()).collect();
            continue;
        }
        if let Some(rest) = l.strip_prefix("Dialogue:") {
            if fmt.is_empty() {
                fmt = vec![
                    "layer".into(), "start".into(), "end".into(), "style".into(),
                    "name".into(), "marginl".into(), "marginr".into(), "marginv".into(),
                    "effect".into(), "text".into(),
                ];
            }
            let parts: Vec<&str> = rest.splitn(fmt.len(), ',').collect();
            let get = |name: &str| -> &str {
                fmt.iter()
                    .position(|f| f == name)
                    .and_then(|i| parts.get(i).copied())
                    .unwrap_or("")
            };
            let s = get("start").trim();
            let e = get("end").trim();
            let t = get("text");
            if s.is_empty() || e.is_empty() {
                continue;
            }
            out.push_str(&format!("{} --> {}\n{}\n\n", ass_time(s), ass_time(e), ass_text(t)));
        }
    }
    out
}

// ───────────────────────────── Handlers ─────────────────────────────

async fn index() -> Html<&'static str> {
    Html(INDEX_HTML)
}

// ───────────────────────────── 站点设置（平台名称 / LOGO / 备案信息） ─────────────────────────────

const DEFAULT_SITE_SUB: &str = "局域网视频库";

fn setting_get(db: &Connection, key: &str) -> Option<String> {
    db.query_row("SELECT value FROM settings WHERE key=?1", params![key], |r| r.get::<_, String>(0)).ok()
}

fn setting_set(db: &Connection, key: &str, value: &str) -> rusqlite::Result<()> {
    db.execute(
        "INSERT INTO settings(key, value) VALUES(?1, ?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        params![key, value],
    )
    .map(|_| ())
}

fn branding_dir(st: &AppState) -> PathBuf {
    st.cfg.data.join("branding")
}

fn current_site_name(st: &AppState) -> String {
    let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
    setting_get(&db, "site_name")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| st.cfg.name.clone())
}

fn logo_ext_from_magic(b: &[u8]) -> Option<&'static str> {
    if b.len() >= 8 && &b[0..8] == b"\x89PNG\r\n\x1a\n" {
        return Some("png");
    }
    if b.len() >= 3 && b[0] == 0xff && b[1] == 0xd8 && b[2] == 0xff {
        return Some("jpg");
    }
    if b.len() >= 12 && &b[0..4] == b"RIFF" && &b[8..12] == b"WEBP" {
        return Some("webp");
    }
    None
}

/// 站点对外可见信息（公开：登录页需要展示名称/LOGO/备案）
fn site_info(st: &AppState) -> Value {
    let (name, sub, footer_icp, footer_icp_url, footer_text, logo_file, logo_ts) = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let name = setting_get(&db, "site_name")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| st.cfg.name.clone());
        (
            name,
            setting_get(&db, "site_sub").unwrap_or_else(|| DEFAULT_SITE_SUB.to_string()),
            setting_get(&db, "footer_icp").unwrap_or_default(),
            setting_get(&db, "footer_icp_url").unwrap_or_default(),
            setting_get(&db, "footer_text").unwrap_or_default(),
            setting_get(&db, "logo_file").unwrap_or_default(),
            setting_get(&db, "logo_ts").unwrap_or_default(),
        )
    };
    let has_logo = !logo_file.is_empty() && branding_dir(st).join(&logo_file).is_file();
    let logo = if has_logo {
        Some(format!("/api/site/logo?v={logo_ts}"))
    } else {
        None
    };
    let admin_2fa = admin_2fa_enabled(st);
    json!({
        "name": name,
        "sub": sub,
        "logo": logo,
        "footer_icp": footer_icp,
        "footer_icp_url": footer_icp_url,
        "footer_text": footer_text,
        "theme": theme_info(st),
        "protect": protect_info(st),
        "admin_2fa": admin_2fa,
    })
}

// ───────────── 播放保护（防录屏 / 用户水印，全局开关） ─────────────

fn protect_info(st: &AppState) -> Value {
    let (a, w) = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        (
            setting_get(&db, "protect_anti_record").unwrap_or_else(|| "1".into()),
            setting_get(&db, "protect_watermark").unwrap_or_else(|| "1".into()),
        )
    };
    json!({ "anti_record": a != "0", "watermark": w != "0" })
}

#[derive(Deserialize)]
struct ProtectBody {
    #[serde(default)]
    anti_record: Option<bool>,
    #[serde(default)]
    watermark: Option<bool>,
}

async fn admin_protect_put(
    State(st): State<AppState>,
    Extension(ci): Extension<ClientIp>,
    Json(b): Json<ProtectBody>,
) -> Response {
    if b.anti_record.is_none() && b.watermark.is_none() {
        return err_json(StatusCode::BAD_REQUEST, "请至少提供一个开关（anti_record / watermark）");
    }
    let cur = protect_info(&st);
    let anti = b
        .anti_record
        .unwrap_or_else(|| cur["anti_record"].as_bool().unwrap_or(true));
    let wm = b
        .watermark
        .unwrap_or_else(|| cur["watermark"].as_bool().unwrap_or(true));
    {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let _ = setting_set(&db, "protect_anti_record", if anti { "1" } else { "0" });
        let _ = setting_set(&db, "protect_watermark", if wm { "1" } else { "0" });
    }
    audit_log(
        &st,
        &ci.0,
        "admin",
        "admin",
        "修改播放保护",
        "",
        &format!(
            "防录屏保护：{}；用户水印：{}",
            if anti { "开启" } else { "关闭" },
            if wm { "开启" } else { "关闭" }
        ),
    );
    Json(json!({ "ok": true, "protect": protect_info(&st) })).into_response()
}

// ───────────── 主题（白天/夜间 + 内置图片主题 + 自定义主色/背景） ─────────────

fn builtin_theme_image(preset: &str) -> Option<(&'static [u8], &'static str)> {
    match preset {
        "star" => Some((include_bytes!("../assets/themes/star.jpg"), "image/jpeg")),
        "pine" => Some((include_bytes!("../assets/themes/pine.jpg"), "image/jpeg")),
        "dawn" => Some((include_bytes!("../assets/themes/dawn.jpg"), "image/jpeg")),
        _ => None,
    }
}

fn theme_custom_file(st: &AppState) -> Option<PathBuf> {
    let dir = st.cfg.data.join("branding");
    for ext in ["jpg", "png", "webp"] {
        let p = dir.join(format!("theme_bg.{ext}"));
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

fn theme_info(st: &AppState) -> Value {
    let (mode, accent, bg, bg_ts) = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        (
            setting_get(&db, "theme_mode").unwrap_or_else(|| "dark".into()),
            setting_get(&db, "theme_accent").unwrap_or_default(),
            setting_get(&db, "theme_bg").unwrap_or_default(),
            setting_get(&db, "theme_bg_ts").unwrap_or_default(),
        )
    };
    let custom_exists = theme_custom_file(st).is_some();
    let bg_url: Option<String> = if let Some(preset) = bg.strip_prefix("builtin:") {
        if matches!(preset, "star" | "pine" | "dawn") {
            Some(format!("/api/theme/bg?p={preset}"))
        } else {
            None
        }
    } else if bg == "custom" && custom_exists {
        Some(format!("/api/theme/bg?p=custom&v={bg_ts}"))
    } else {
        None
    };
    let custom_url = if custom_exists {
        Some(format!("/api/theme/bg?p=custom&v={bg_ts}"))
    } else {
        None
    };
    json!({
        "mode": mode,
        "accent": accent,
        "bg": bg,
        "bg_url": bg_url,
        "custom_url": custom_url,
    })
}

async fn api_theme_bg(
    State(st): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    // ?p=star|pine|dawn|custom 直接按参数取图（设置页缩略图/预览用）；不带 p 时按当前设置返回
    let bg = match q.get("p").map(|s| s.as_str()) {
        Some(p @ ("star" | "pine" | "dawn")) => format!("builtin:{p}"),
        Some("custom") => "custom".to_string(),
        _ => {
            let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
            setting_get(&db, "theme_bg").unwrap_or_default()
        }
    };
    if let Some(preset) = bg.strip_prefix("builtin:") {
        if let Some((bytes, ct)) = builtin_theme_image(preset) {
            return Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, ct)
                .header(header::CACHE_CONTROL, "public, max-age=86400")
                .body(Body::from(bytes))
                .unwrap();
        }
    }
    if bg == "custom" {
        if let Some(path) = theme_custom_file(&st) {
            if let Ok(bytes) = tokio::fs::read(&path).await {
                let ct = match path
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or("")
                    .to_lowercase()
                    .as_str()
                {
                    "png" => "image/png",
                    "webp" => "image/webp",
                    _ => "image/jpeg",
                };
                return Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, ct)
                    .header(header::CACHE_CONTROL, "public, max-age=86400")
                    .body(Body::from(bytes))
                    .unwrap();
            }
        }
    }
    err_json(StatusCode::NOT_FOUND, "未设置主题背景")
}

#[derive(Deserialize)]
struct ThemeBody {
    #[serde(default)]
    mode: String,
    #[serde(default)]
    accent: String,
    #[serde(default)]
    bg: String,
}

async fn admin_theme_put(
    State(st): State<AppState>,
    Extension(ci): Extension<ClientIp>,
    Json(b): Json<ThemeBody>,
) -> Response {
    let mode = b.mode.trim().to_string();
    if !matches!(mode.as_str(), "dark" | "light") {
        return err_json(StatusCode::BAD_REQUEST, "主题模式需为 dark 或 light");
    }
    let accent = b.accent.trim().to_string();
    if !accent.is_empty() {
        let bytes = accent.as_bytes();
        let ok = bytes.len() == 7
            && bytes[0] == b'#'
            && bytes[1..].iter().all(|c| c.is_ascii_hexdigit());
        if !ok {
            return err_json(StatusCode::BAD_REQUEST, "主题色需为空或 #RRGGBB 格式");
        }
    }
    let bg = b.bg.trim().to_string();
    if !matches!(bg.as_str(), "" | "builtin:star" | "builtin:pine" | "builtin:dawn" | "custom") {
        return err_json(StatusCode::BAD_REQUEST, "不支持的背景主题");
    }
    let bg_check = if bg == "custom" && theme_custom_file(&st).is_none() {
        "尚未上传自定义背景图，请先上传"
    } else {
        ""
    };
    if !bg_check.is_empty() {
        return err_json(StatusCode::BAD_REQUEST, bg_check);
    }
    {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let _ = setting_set(&db, "theme_mode", &mode);
        let _ = setting_set(&db, "theme_accent", &accent);
        let _ = setting_set(&db, "theme_bg", &bg);
    }
    audit_log(
        &st,
        &ci.0,
        "admin",
        "admin",
        "修改主题设置",
        &mode,
        &format!(
            "主色「{}」，背景「{}」",
            if accent.is_empty() { "默认" } else { &accent },
            if bg.is_empty() { "无" } else { &bg }
        ),
    );
    Json(json!({ "ok": true, "theme": theme_info(&st) })).into_response()
}

async fn admin_theme_bg_upload(
    State(st): State<AppState>,
    Extension(ci): Extension<ClientIp>,
    mut mp: Multipart,
) -> Response {
    let mut field = match mp.next_field().await {
        Ok(Some(f)) => f,
        _ => return err_json(StatusCode::BAD_REQUEST, "未收到上传文件（multipart 字段 file）"),
    };
    let cap: usize = 3 * 1024 * 1024 + 1;
    let mut buf: Vec<u8> = Vec::new();
    loop {
        match field.chunk().await {
            Ok(Some(c)) => {
                if buf.len() + c.len() > cap {
                    return err_json(StatusCode::BAD_REQUEST, "背景图不能超过 3 MB");
                }
                buf.extend_from_slice(&c);
            }
            Ok(None) => break,
            Err(e) => return err_json(StatusCode::BAD_REQUEST, &format!("上传中断: {e}")),
        }
    }
    if buf.is_empty() {
        return err_json(StatusCode::BAD_REQUEST, "文件为空");
    }
    let ext = match logo_ext_from_magic(&buf) {
        Some(e) => e,
        None => return err_json(StatusCode::BAD_REQUEST, "仅支持 JPG / PNG / WEBP 图片（按文件内容识别）"),
    };
    let dir = branding_dir(&st);
    if let Err(e) = fs::create_dir_all(&dir) {
        return err_json(StatusCode::INTERNAL_SERVER_ERROR, &format!("创建目录失败: {e}"));
    }
    for old in ["theme_bg.jpg", "theme_bg.png", "theme_bg.webp"] {
        let p = dir.join(old);
        let _ = fs::remove_file(&p);
    }
    let fname = format!("theme_bg.{ext}");
    if let Err(e) = fs::write(dir.join(&fname), &buf) {
        return err_json(StatusCode::INTERNAL_SERVER_ERROR, &format!("写入失败: {e}"));
    }
    let ts = now_secs();
    {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let _ = setting_set(&db, "theme_bg", "custom");
        let _ = setting_set(&db, "theme_bg_ts", &ts.to_string());
    }
    audit_log(&st, &ci.0, "admin", "admin", "上传主题背景", &fname, &format!("{} KB", (buf.len() + 512) / 1024));
    Json(json!({ "ok": true, "theme": theme_info(&st) })).into_response()
}

async fn admin_theme_bg_delete(
    State(st): State<AppState>,
    Extension(ci): Extension<ClientIp>,
) -> Json<Value> {
    {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let _ = setting_set(&db, "theme_bg", "");
        let _ = setting_set(&db, "theme_bg_ts", "");
    }
    let dir = branding_dir(&st);
    for old in ["theme_bg.jpg", "theme_bg.png", "theme_bg.webp"] {
        let _ = fs::remove_file(dir.join(old));
    }
    audit_log(&st, &ci.0, "admin", "admin", "移除主题背景", "", "主题背景已清空");
    Json(json!({ "ok": true, "theme": theme_info(&st) }))
}

async fn api_site(State(st): State<AppState>) -> Json<Value> {
    Json(site_info(&st))
}

async fn api_site_logo(State(st): State<AppState>) -> Response {
    let file = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        setting_get(&db, "logo_file").unwrap_or_default()
    };
    if file.is_empty() {
        return err_json(StatusCode::NOT_FOUND, "未设置 LOGO");
    }
    let bytes = match tokio::fs::read(branding_dir(&st).join(&file)).await {
        Ok(b) => b,
        Err(_) => return err_json(StatusCode::NOT_FOUND, "LOGO 文件不存在"),
    };
    let ct = match file.rsplit('.').next().unwrap_or("").to_lowercase().as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        _ => "application/octet-stream",
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, ct)
        .header(header::CACHE_CONTROL, "public, max-age=86400")
        .body(Body::from(bytes))
        .unwrap()
}

fn transcode_info(st: &AppState) -> Value {
    let (on, encoder) = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        (
            setting_get(&db, "auto_variants").map(|v| v == "1").unwrap_or(false),
            transcode_encoder_setting(&db),
        )
    };
    let effective = resolve_transcode_encoder(st, &encoder);
    json!({
        "auto_variants": on,
        "encoder": encoder,
        "effective_encoder": effective,
        "available_encoders": st.encoders,
        "encoder_options": TRANSCODE_ENCODER_OPTIONS,
    })
}

#[derive(Deserialize)]
struct TranscodeBody {
    #[serde(default)]
    auto_variants: Option<bool>,
    #[serde(default)]
    encoder: Option<String>,
}

async fn admin_transcode_put(
    State(st): State<AppState>,
    Extension(ci): Extension<ClientIp>,
    Json(b): Json<TranscodeBody>,
) -> Response {
    if b.auto_variants.is_none() && b.encoder.is_none() {
        return err_json(StatusCode::BAD_REQUEST, "请提供 auto_variants 或 encoder");
    }
    let enc_new: Option<String> = match &b.encoder {
        Some(e) => {
            let e = e.trim().to_string();
            if !TRANSCODE_ENCODER_OPTIONS.contains(&e.as_str()) {
                return err_json(StatusCode::BAD_REQUEST, "编码器仅支持 auto / libx264 / nvenc / qsv");
            }
            Some(e)
        }
        None => None,
    };
    let mut detail: Vec<String> = Vec::new();
    {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(v) = b.auto_variants {
            let _ = setting_set(&db, "auto_variants", if v { "1" } else { "0" });
            detail.push(format!("自动转码新视频：{}", if v { "开启" } else { "关闭" }));
        }
        if let Some(e) = &enc_new {
            let _ = setting_set(&db, "transcode_encoder", e);
            detail.push(format!("转码编码器：{e}"));
        }
    }
    audit_log(
        &st,
        &ci.0,
        "admin",
        "admin",
        "修改转码设置",
        "",
        &detail.join("；"),
    );
    Json(json!({ "ok": true, "transcode": transcode_info(&st) })).into_response()
}

async fn admin_settings_get(State(st): State<AppState>) -> Json<Value> {
    let mut v = site_info(&st);
    if let Some(obj) = v.as_object_mut() {
        obj.insert("transcode".into(), transcode_info(&st));
        obj.insert("playback".into(), playback_info(&st));
    }
    Json(v)
}

#[derive(Deserialize)]
struct SettingsBody {
    name: String,
    #[serde(default)]
    sub: String,
    #[serde(default)]
    footer_icp: String,
    #[serde(default)]
    footer_icp_url: String,
    #[serde(default)]
    footer_text: String,
}

async fn admin_settings_put(
    State(st): State<AppState>,
    Extension(ci): Extension<ClientIp>,
    Json(b): Json<SettingsBody>,
) -> Response {
    let name = b.name.trim().to_string();
    if name.is_empty() || name.chars().count() > 32 {
        return err_json(StatusCode::BAD_REQUEST, "平台名称需为 1–32 个字符");
    }
    let sub = b.sub.trim().to_string();
    if sub.chars().count() > 40 {
        return err_json(StatusCode::BAD_REQUEST, "副标题最多 40 个字符");
    }
    let icp = b.footer_icp.trim().to_string();
    if icp.chars().count() > 80 {
        return err_json(StatusCode::BAD_REQUEST, "备案信息最多 80 个字符");
    }
    let url = b.footer_icp_url.trim().to_string();
    if !url.is_empty()
        && (!(url.starts_with("http://") || url.starts_with("https://"))
            || url.chars().count() > 200
            || url.chars().any(|c| c.is_whitespace()))
    {
        return err_json(
            StatusCode::BAD_REQUEST,
            "备案链接需为空，或以 http(s):// 开头、≤200 字符且不含空白",
        );
    }
    let foot = b.footer_text.trim().to_string();
    if foot.chars().count() > 120 {
        return err_json(StatusCode::BAD_REQUEST, "底部文案最多 120 个字符");
    }
    {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let _ = setting_set(&db, "site_name", &name);
        let _ = setting_set(&db, "site_sub", &sub);
        let _ = setting_set(&db, "footer_icp", &icp);
        let _ = setting_set(&db, "footer_icp_url", &url);
        let _ = setting_set(&db, "footer_text", &foot);
    }
    audit_log(
        &st,
        &ci.0,
        "admin",
        "admin",
        "修改站点设置",
        &name,
        &format!(
            "副标题「{}」；备案「{}」；底部文案「{}」{}",
            sub,
            icp,
            foot,
            if url.is_empty() { String::new() } else { format!("；备案链接 {url}") }
        ),
    );
    Json(site_info(&st)).into_response()
}

async fn admin_logo_upload(
    State(st): State<AppState>,
    Extension(ci): Extension<ClientIp>,
    mut mp: Multipart,
) -> Response {
    let mut field = match mp.next_field().await {
        Ok(Some(f)) => f,
        _ => return err_json(StatusCode::BAD_REQUEST, "未收到上传文件（multipart 字段 file）"),
    };
    let cap: usize = 1024 * 1024 + 1;
    let mut buf: Vec<u8> = Vec::new();
    loop {
        match field.chunk().await {
            Ok(Some(c)) => {
                if buf.len() + c.len() > cap {
                    return err_json(StatusCode::BAD_REQUEST, "LOGO 文件不能超过 1 MB");
                }
                buf.extend_from_slice(&c);
            }
            Ok(None) => break,
            Err(e) => return err_json(StatusCode::BAD_REQUEST, &format!("上传中断: {e}")),
        }
    }
    if buf.is_empty() {
        return err_json(StatusCode::BAD_REQUEST, "文件为空");
    }
    let ext = match logo_ext_from_magic(&buf) {
        Some(e) => e,
        None => return err_json(StatusCode::BAD_REQUEST, "仅支持 PNG / JPG / WEBP 图片（按文件内容识别）"),
    };
    let dir = branding_dir(&st);
    if let Err(e) = fs::create_dir_all(&dir) {
        return err_json(StatusCode::INTERNAL_SERVER_ERROR, &format!("创建目录失败: {e}"));
    }
    let fname = format!("logo.{ext}");
    for old in ["logo.png", "logo.jpg", "logo.webp"] {
        if old != fname {
            let _ = fs::remove_file(dir.join(old));
        }
    }
    if let Err(e) = fs::write(dir.join(&fname), &buf) {
        return err_json(StatusCode::INTERNAL_SERVER_ERROR, &format!("写入失败: {e}"));
    }
    let ts = now_secs();
    {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let _ = setting_set(&db, "logo_file", &fname);
        let _ = setting_set(&db, "logo_ts", &ts.to_string());
    }
    audit_log(
        &st,
        &ci.0,
        "admin",
        "admin",
        "上传站点LOGO",
        &fname,
        &format!("{} KB", (buf.len() + 512) / 1024),
    );
    Json(site_info(&st)).into_response()
}

async fn admin_logo_reset(State(st): State<AppState>, Extension(ci): Extension<ClientIp>) -> Json<Value> {
    {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let _ = setting_set(&db, "logo_file", "");
        let _ = setting_set(&db, "logo_ts", "");
    }
    let dir = branding_dir(&st);
    for old in ["logo.png", "logo.jpg", "logo.webp"] {
        let _ = fs::remove_file(dir.join(old));
    }
    audit_log(&st, &ci.0, "admin", "admin", "重置站点LOGO", "", "恢复为内置默认 LOGO");
    Json(site_info(&st))
}

// 健康检查：匿名仅返回存活状态，不暴露内部信息（媒体路径 / 视频数量 / 版本等）
async fn api_health() -> Json<Value> {
    Json(json!({ "status": "ok" }))
}

// ───────────────────────────── 扩容硬盘：新盘自动识别 / 存储块 ─────────────────────────────

fn storage_root(cfg: &Config) -> PathBuf {
    match cfg.data.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.join("storage"),
        _ => PathBuf::from("storage"),
    }
}

fn cmd_out(prog: &str, args: &[&str]) -> Result<String, String> {
    match std::process::Command::new(prog).args(args).output() {
        Ok(o) if o.status.success() => Ok(String::from_utf8_lossy(&o.stdout).to_string()),
        Ok(o) => Err(format!(
            "{prog} {} 失败: {}",
            args.join(" "),
            String::from_utf8_lossy(&o.stderr).trim()
        )),
        Err(e) => Err(format!("{prog}: {e}")),
    }
}

fn mounted_points() -> Vec<String> {
    let mut v = Vec::new();
    if let Ok(s) = fs::read_to_string("/proc/mounts") {
        for line in s.lines() {
            let p: Vec<&str> = line.split_whitespace().collect();
            if p.len() >= 2 {
                v.push(p[1].to_string());
            }
        }
    }
    v
}

fn is_mounted_at(mount_dir: &str) -> bool {
    mounted_points().iter().any(|m| m == mount_dir)
}

/// 块设备是否真实接入：读 /sys/block/<kname>/size（512B 扇区数）> 0。
/// 已 detach 的 loop 设备 sysfs 节点仍在但 size 为 0；被拔掉的盘 sysfs 节点消失。
fn block_device_present(device: &str) -> bool {
    let kname = device.rsplit('/').next().unwrap_or(device);
    match fs::read_to_string(format!("/sys/block/{kname}/size")) {
        Ok(s) => s.trim().parse::<u64>().map(|n| n > 0).unwrap_or(false),
        Err(_) => false,
    }
}

fn df_total_bytes(path: &str) -> Option<i64> {
    let out = cmd_out("df", &["-P", "-B1", path]).ok()?;
    let line = out.lines().nth(1)?;
    let f: Vec<&str> = line.split_whitespace().collect();
    f.get(1).and_then(|x| x.replace(',', "").parse::<i64>().ok())
}

struct DiskInfo {
    kname: String,
    path: String,
    dtype: String,
    size: i64,
    fstype: String,
    mountpoint: String,
    ro: bool,
    model: String,
    serial: String,
    has_children: bool,
}

fn list_block_devices() -> Vec<DiskInfo> {
    let mut out = Vec::new();
    let json = match cmd_out(
        "lsblk",
        &["-J", "-b", "-o", "NAME,KNAME,PATH,TYPE,SIZE,FSTYPE,MOUNTPOINT,RO,MODEL,SERIAL"],
    ) {
        Ok(s) => s,
        Err(_) => return out,
    };
    let v: Value = match serde_json::from_str(&json) {
        Ok(x) => x,
        Err(_) => return out,
    };
    if let Some(arr) = v.get("blockdevices").and_then(|x| x.as_array()) {
        for d in arr {
            let gs = |k: &str| d.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
            let boolv = |k: &str| match d.get(k) {
                Some(Value::Bool(b)) => *b,
                Some(Value::String(s)) => s == "1" || s == "true",
                Some(Value::Number(n)) => n.as_i64() == Some(1),
                _ => false,
            };
            let size = d
                .get("size")
                .and_then(|x| x.as_i64())
                .or_else(|| d.get("size").and_then(|x| x.as_str()).and_then(|s| s.parse().ok()))
                .unwrap_or(0);
            let has_children = d
                .get("children")
                .map(|c| c.as_array().map(|a| !a.is_empty()).unwrap_or(false))
                .unwrap_or(false);
            out.push(DiskInfo {
                kname: gs("kname"),
                path: gs("path"),
                dtype: gs("type"),
                size,
                fstype: gs("fstype"),
                mountpoint: gs("mountpoint"),
                ro: boolv("ro"),
                model: gs("model"),
                serial: gs("serial"),
                has_children,
            });
        }
    }
    out
}

fn insert_disk_row(st: &AppState, d: &DiskInfo, mount_dir: &str, fsname: &str, usable: i64, status: &str, error: &str) {
    let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
    let now = now_secs();
    let _ = db.execute(
        "INSERT INTO storage_disks(kname, device, model, serial, size_bytes, usable_bytes, fs, mount_dir, status, error, created_at, updated_at)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?11)",
        params![d.kname, d.path, d.model, d.serial, d.size, usable, fsname, mount_dir, status, error, now],
    );
}

/// 已登记硬盘：未挂载则重挂，设备消失则标记 missing（开机/插拔自愈）
fn ensure_registered_disks(st: &AppState) -> Vec<String> {
    let mut logs = Vec::new();
    let rows: Vec<(i64, String, String, String)> = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let mut v = Vec::new();
        if let Ok(mut stmt) = db.prepare("SELECT id, device, mount_dir, status FROM storage_disks") {
            if let Ok(iter) = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))) {
                for x in iter.flatten() {
                    v.push(x);
                }
            }
        }
        v
    };
    let mounted = mounted_points();
    for (id, device, mount_dir, status) in rows {
        if mounted.iter().any(|m| m == &mount_dir) {
            if status != "ready" {
                let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
                let _ = db.execute(
                    "UPDATE storage_disks SET status='ready', error='', updated_at=?2 WHERE id=?1",
                    params![id, now_secs()],
                );
            }
            continue;
        }
        if block_device_present(&device) {
            let _ = fs::create_dir_all(&mount_dir);
            match cmd_out("mount", &["-o", "noatime", &device, &mount_dir]) {
                Ok(_) => {
                    let usable = df_total_bytes(&mount_dir).unwrap_or(0);
                    let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
                    let _ = db.execute(
                        "UPDATE storage_disks SET status='ready', error='',
                            usable_bytes=CASE WHEN usable_bytes>0 THEN usable_bytes ELSE ?2 END, updated_at=?3 WHERE id=?1",
                        params![id, usable, now_secs()],
                    );
                    logs.push(format!("硬盘 {device} 已重新挂载到 {mount_dir}"));
                }
                Err(e) => {
                    if status != "error" {
                        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
                        let _ = db.execute(
                            "UPDATE storage_disks SET status='error', error=?2, updated_at=?3 WHERE id=?1",
                            params![id, e, now_secs()],
                        );
                    }
                }
            }
        } else if status != "missing" {
            let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
            let _ = db.execute(
                "UPDATE storage_disks SET status='missing', error='设备不存在（已拔出或未接入）', updated_at=?2 WHERE id=?1",
                params![id, now_secs()],
            );
            logs.push(format!("硬盘 {device} 已离线（{mount_dir} 未挂载）"));
        }
    }
    logs
}

/// 扫描空盘并自动初始化（格式化 + 挂载 + 登记）。只处理「整盘无分区、无文件系统签名、未挂载、非只读、≥64MB」的设备
fn auto_provision_disks(st: &AppState) -> Vec<String> {
    let mut logs = ensure_registered_disks(st);
    if !st.cfg.auto_disk {
        return logs;
    }
    let root = storage_root(&st.cfg);
    let _ = fs::create_dir_all(&root);
    let known: HashSet<String> = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let mut set = HashSet::new();
        if let Ok(mut stmt) = db.prepare("SELECT device FROM storage_disks") {
            if let Ok(iter) = stmt.query_map([], |r| r.get::<_, String>(0)) {
                for d in iter.flatten() {
                    set.insert(d);
                }
            }
        }
        set
    };
    for d in list_block_devices() {
        let is_loop = d.dtype == "loop";
        if !(d.dtype == "disk" || (is_loop && st.cfg.allow_loop_disks)) {
            continue;
        }
        if d.has_children || d.size < 64 * 1024 * 1024 || d.ro {
            continue;
        }
        if !d.fstype.is_empty() || !d.mountpoint.is_empty() {
            continue;
        }
        if d.path.is_empty() || known.contains(&d.path) {
            continue;
        }
        // 双保险：blkid 探测到任何签名则不碰
        if let Ok(o) = std::process::Command::new("blkid").args(["-p", &d.path]).output() {
            if o.status.success() && !String::from_utf8_lossy(&o.stdout).trim().is_empty() {
                continue;
            }
        }
        let mount_dir = root.join(&d.kname);
        let mdir = mount_dir.to_string_lossy().to_string();
        let _ = fs::create_dir_all(&mount_dir);
        let label: String = format!(
            "VH_{}",
            d.kname
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
                .take(12)
                .collect::<String>()
        );
        let mut fsname = "ext4";
        let mut okfs = cmd_out("mkfs.ext4", &["-q", "-F", "-L", &label, &d.path]).is_ok();
        if !okfs && cmd_out("mkfs.xfs", &["-f", "-L", &label, &d.path]).is_ok() {
            fsname = "xfs";
            okfs = true;
        }
        if !okfs {
            insert_disk_row(st, &d, &mdir, fsname, 0, "error", "格式化失败（mkfs.ext4 / mkfs.xfs）");
            logs.push(format!("新硬盘 {} 初始化失败：格式化失败", d.path));
            continue;
        }
        match cmd_out("mount", &["-o", "noatime", &d.path, &mdir]) {
            Ok(_) => {
                let usable = df_total_bytes(&mdir).unwrap_or(d.size);
                insert_disk_row(st, &d, &mdir, fsname, usable, "ready", "");
                logs.push(format!(
                    "新硬盘 {} 已自动初始化（{fsname}）并挂载到 {mdir}，可用 {}",
                    d.path,
                    fmt_bytes(usable)
                ));
            }
            Err(e) => {
                insert_disk_row(st, &d, &mdir, fsname, 0, "error", &e);
                logs.push(format!("新硬盘 {} 挂载失败: {e}", d.path));
            }
        }
    }
    logs
}

fn block_used_bytes(db: &Connection, bpath: &str) -> i64 {
    let prefix = format!("{}/", bpath.trim_end_matches('/'));
    let n = prefix.chars().count() as i64;
    db.query_row(
        "SELECT COALESCE(SUM(size),0) FROM videos WHERE substr(path,1,?1)=?2",
        params![n, prefix],
        |r| r.get::<_, i64>(0),
    )
    .unwrap_or(0)
}

/// 为分组挑选剩余空间最大且能容纳 need 字节的可用存储块
fn pick_block_for(db: &Connection, group_id: i64, need: i64) -> Option<(i64, String)> {
    let mut best: Option<(i64, String, i64)> = None;
    if let Ok(mut stmt) = db.prepare(
        "SELECT b.id, b.path, b.size_bytes FROM storage_blocks b JOIN storage_disks d ON d.id=b.disk_id
         WHERE b.group_id=?1 AND d.status='ready' ORDER BY b.id",
    ) {
        if let Ok(iter) = stmt.query_map(params![group_id], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?))
        }) {
            for (id, path, size) in iter.flatten() {
                if path.is_empty() || !FsPath::new(&path).is_dir() {
                    continue;
                }
                let used = block_used_bytes(db, &path);
                let free = size - used;
                if free >= need && best.as_ref().map(|b| free > b.2).unwrap_or(true) {
                    best = Some((id, path, free));
                }
            }
        }
    }
    best.map(|(id, path, _)| (id, path))
}

/// 把临时文件转正到目标目录：同文件系统用 rename；跨文件系统（新硬盘挂载点）复制后删除临时文件
async fn move_file_into(temp: PathBuf, dest_dir: PathBuf, fname: String) -> Result<(String, String), String> {
    tokio::task::spawn_blocking(move || {
        let _ = fs::create_dir_all(&dest_dir);
        let (target_name, target) = unique_target(&dest_dir, &fname);
        if fs::rename(&temp, &target).is_ok() {
            return Ok((target_name, target.to_string_lossy().to_string()));
        }
        match fs::copy(&temp, &target) {
            Ok(_) => {
                let _ = fs::remove_file(&temp);
                Ok((target_name, target.to_string_lossy().to_string()))
            }
            Err(e) => {
                let _ = fs::remove_file(&target);
                Err(format!("{e}"))
            }
        }
    })
    .await
    .unwrap_or_else(|e| Err(format!("任务异常 {e}")))
}

// ───────────────────────────── 资源监控 ─────────────────────────────

fn read_cpu_times() -> Option<(u64, u64)> {
    let s = fs::read_to_string("/proc/stat").ok()?;
    let line = s.lines().next()?;
    let mut it = line.split_whitespace();
    if it.next()? != "cpu" {
        return None;
    }
    let vals: Vec<u64> = it.filter_map(|x| x.parse::<u64>().ok()).collect();
    if vals.len() < 4 {
        return None;
    }
    let idle = vals[3] + vals.get(4).copied().unwrap_or(0);
    let total: u64 = vals.iter().take(8).sum();
    Some((idle, total))
}

fn read_meminfo() -> (i64, i64, i64, i64) {
    let mut map: HashMap<String, i64> = HashMap::new();
    if let Ok(s) = fs::read_to_string("/proc/meminfo") {
        for line in s.lines() {
            if let Some((k, v)) = line.split_once(':') {
                let kb = v.trim().trim_end_matches("kB").trim().parse::<i64>().unwrap_or(0);
                map.insert(k.to_string(), kb);
            }
        }
    }
    let g = |k: &str| *map.get(k).unwrap_or(&0);
    let total = g("MemTotal") * 1024;
    let avail = if map.contains_key("MemAvailable") {
        g("MemAvailable") * 1024
    } else {
        (g("MemFree") + g("Buffers") + g("Cached")) * 1024
    };
    let used = (total - avail).max(0);
    let stotal = g("SwapTotal") * 1024;
    let sfree = g("SwapFree") * 1024;
    (total, used, stotal, (stotal - sfree).max(0))
}

fn read_loadavg() -> (f64, f64, f64) {
    let s = fs::read_to_string("/proc/loadavg").unwrap_or_default();
    let v: Vec<f64> = s
        .split_whitespace()
        .take(3)
        .filter_map(|x| x.parse().ok())
        .collect();
    (
        v.first().copied().unwrap_or(0.0),
        v.get(1).copied().unwrap_or(0.0),
        v.get(2).copied().unwrap_or(0.0),
    )
}

fn read_uptime() -> f64 {
    fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|s| s.split_whitespace().next().and_then(|x| x.parse::<f64>().ok()))
        .unwrap_or(0.0)
}

fn read_disks() -> Vec<Value> {
    let mut out = Vec::new();
    if let Ok(o) = std::process::Command::new("df").args(["-P", "-B1"]).output() {
        let text = String::from_utf8_lossy(&o.stdout);
        for line in text.lines().skip(1) {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() < 6 {
                continue;
            }
            let dev = parts[0];
            if !dev.starts_with("/dev/") || dev.starts_with("/dev/loop") {
                continue;
            }
            let total: i64 = parts[1].parse().unwrap_or(0);
            if total <= 0 {
                continue;
            }
            let used: i64 = parts[2].parse().unwrap_or(0);
            let avail: i64 = parts[3].parse().unwrap_or(0);
            let mount = parts[5..].join(" ");
            let percent = (used as f64 / total as f64 * 1000.0).round() / 10.0;
            out.push(json!({
                "device": dev, "mount": mount, "total": total, "used": used,
                "available": avail, "percent": percent
            }));
        }
    }
    out
}

async fn api_resources(State(st): State<AppState>, Extension(actor): Extension<Actor>) -> Json<Value> {
    let is_admin = actor.is_admin();
    let uid = actor.user_id().unwrap_or(0);
    let mut server = Value::Null;
    if is_admin {
        let t1 = read_cpu_times();
        tokio::time::sleep(Duration::from_millis(250)).await;
        let t2 = read_cpu_times();
        let cpu_percent = match (t1, t2) {
            (Some((i1, tt1)), Some((i2, tt2))) if tt2 > tt1 => {
                let dt = (tt2 - tt1) as f64;
                let di = i2.saturating_sub(i1) as f64;
                ((1.0 - di / dt) * 100.0).clamp(0.0, 100.0)
            }
            _ => 0.0,
        };
        let (mtotal, mused, stotal, sused) = read_meminfo();
        let (l1, l5, l15) = read_loadavg();
        let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
        let hostname = fs::read_to_string("/proc/sys/kernel/hostname")
            .unwrap_or_default()
            .trim()
            .to_string();
        let (lib_bytes, vid_count): (i64, i64) = {
            let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
            db.query_row("SELECT COALESCE(SUM(size),0), COUNT(*) FROM videos", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap_or((0, 0))
        };
        server = json!({
            "cpu": {"percent": (cpu_percent * 10.0).round() / 10.0, "cores": cores, "load1": l1, "load5": l5, "load15": l15},
            "memory": {"total": mtotal, "used": mused, "swap_total": stotal, "swap_used": sused},
            "disks": read_disks(),
            "uptime": read_uptime().round(),
            "hostname": hostname,
            "library_bytes": lib_bytes,
            "video_count": vid_count,
        });
    }
    let groups = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        list_groups(&db, is_admin, uid)
    };
    let (role, username): (&str, String) = match &actor {
        Actor::Admin => ("admin", "admin".to_string()),
        Actor::User { username, .. } => ("user", username.clone()),
    };
    Json(json!({"role": role, "username": username, "server": server, "groups": groups}))
}

/// 分组列表（含资源使用量）：管理员全部；普通用户仅被授权的分组
fn list_groups(db: &Connection, is_admin: bool, uid: i64) -> Vec<Value> {
    let mut groups: Vec<Value> = Vec::new();
    if is_admin {
        if let Ok(mut gs) = db.prepare(
            "SELECT g.id, g.name, (SELECT COUNT(*) FROM videos WHERE group_id = g.id),
                    COALESCE((SELECT SUM(size) FROM videos WHERE group_id = g.id), 0),
                    g.quota_bytes, g.policy
             FROM groups g ORDER BY g.id",
        ) {
            if let Ok(iter) = gs.query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, String>(5)?,
                ))
            }) {
                for (id, name, count, used, quota, policy) in iter.flatten() {
                    groups.push(json!({
                        "id": id, "name": name, "count": count, "perms": P_ALL,
                        "used_bytes": used, "quota_bytes": quota, "policy": policy
                    }));
                }
            }
        }
    } else if let Ok(mut gs) = db.prepare(
        "SELECT g.id, g.name, ug.perms, (SELECT COUNT(*) FROM videos WHERE group_id = g.id),
                COALESCE((SELECT SUM(size) FROM videos WHERE group_id = g.id), 0),
                g.quota_bytes, g.policy
         FROM user_groups ug JOIN groups g ON g.id = ug.group_id
         WHERE ug.user_id = ?1 ORDER BY g.id",
    ) {
        if let Ok(iter) = gs.query_map(params![uid], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, i64>(5)?,
                r.get::<_, String>(6)?,
            ))
        }) {
            for (id, name, perms, count, used, quota, policy) in iter.flatten() {
                groups.push(json!({
                    "id": id, "name": name, "count": count, "perms": perms,
                    "used_bytes": used, "quota_bytes": quota, "policy": policy
                }));
            }
        }
    }
    groups
}

async fn api_videos(
    State(st): State<AppState>,
    Extension(actor): Extension<Actor>,
    headers: HeaderMap,
) -> Json<Value> {
    let dev = device_id(&headers);
    let is_admin = actor.is_admin();
    let uid = actor.user_id().unwrap_or(0);
    let admin_flag: i64 = if is_admin { 1 } else { 0 };

    struct Row {
        id: String,
        rel: String,
        title: String,
        ext: String,
        size: i64,
        mtime: i64,
        duration: Option<f64>,
        width: Option<i64>,
        height: Option<i64>,
        thumb: i64,
        pos: Option<f64>,
        pdur: Option<f64>,
        pupd: Option<i64>,
        gid: Option<i64>,
        path: String,
        description: String,
        tags: String,
        year: Option<i64>,
        poster_path: String,
        poster_ver: i64,
        series: String,
        season: Option<i64>,
        episode: Option<i64>,
        director: String,
        actors: String,
        rating: Option<f64>,
    }

    let (rows, subs, groups, ungrouped, variants, favs) = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let mut stmt = match db.prepare(
            "SELECT v.id, v.rel, v.title, v.ext, v.size, v.mtime, v.duration, v.width, v.height, v.thumb,
                    p.position, p.duration, p.updated_at, v.group_id, v.path,
                    v.description, v.tags, v.year, v.poster_path, v.poster_ver,
                    v.series, v.season, v.episode, v.director, v.actors, v.rating
             FROM videos v
             LEFT JOIN progress p ON p.video_id = v.id AND p.device = ?1
             WHERE ?2 = 1 OR v.group_id IN (SELECT group_id FROM user_groups WHERE user_id = ?3 AND (perms & 1) != 0)
             ORDER BY v.rel COLLATE NOCASE",
        ) {
            Ok(s) => s,
            Err(_) => return Json(json!({"items": [], "total": 0, "groups": [], "ungrouped": 0})),
        };
        let rows: Vec<Row> = stmt
            .query_map(params![dev, admin_flag, uid], |r| {
                Ok(Row {
                    id: r.get(0)?,
                    rel: r.get(1)?,
                    title: r.get(2)?,
                    ext: r.get(3)?,
                    size: r.get(4)?,
                    mtime: r.get(5)?,
                    duration: r.get(6)?,
                    width: r.get(7)?,
                    height: r.get(8)?,
                    thumb: r.get(9)?,
                    pos: r.get(10)?,
                    pdur: r.get(11)?,
                    pupd: r.get(12)?,
                    gid: r.get(13)?,
                    path: r.get(14)?,
                    description: r.get(15)?,
                    tags: r.get(16)?,
                    year: r.get(17)?,
                    poster_path: r.get(18)?,
                    poster_ver: r.get(19)?,
                    series: r.get(20)?,
                    season: r.get(21)?,
                    episode: r.get(22)?,
                    director: r.get(23)?,
                    actors: r.get(24)?,
                    rating: r.get(25)?,
                })
            })
            .map(|q| q.flatten().collect())
            .unwrap_or_default();

        let mut subs: HashMap<String, Vec<Value>> = HashMap::new();
        if let Ok(mut ss) = db.prepare(
            "SELECT video_id, idx, label, lang FROM subtitles ORDER BY video_id, idx",
        ) {
            if let Ok(iter) = ss.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                ))
            }) {
                for (vid, idx, label, lang) in iter.flatten() {
                    subs.entry(vid).or_default().push(json!({
                        "idx": idx, "label": label, "lang": lang
                    }));
                }
            }
        }

        let groups = list_groups(&db, is_admin, uid);
        let ungrouped: i64 = if is_admin {
            db.query_row("SELECT COUNT(*) FROM videos WHERE group_id IS NULL", [], |r| r.get(0))
                .unwrap_or(0)
        } else {
            0
        };
        let mut variants: HashMap<String, Vec<Value>> = HashMap::new();
        if let Ok(mut vs) = db.prepare(
            "SELECT video_id, quality, width, height, size, status, error, progress FROM video_variants ORDER BY quality DESC",
        ) {
            if let Ok(iter) = vs.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, i64>(7)?,
                ))
            }) {
                for (vid, q, w, h, size, status, error, prog) in iter.flatten() {
                    variants.entry(vid).or_default().push(json!({
                        "quality": q, "label": format!("{q}P"), "width": w, "height": h,
                        "size": size, "status": status, "error": error, "progress": prog
                    }));
                }
            }
        }
        let mut favs: HashSet<String> = HashSet::new();
        if let Ok(mut fs_stmt) = db.prepare("SELECT video_id FROM favorites WHERE user_id=?1") {
            if let Ok(iter) = fs_stmt.query_map(params![uid], |r| r.get::<_, String>(0)) {
                for fid in iter.flatten() {
                    favs.insert(fid);
                }
            }
        }
        (rows, subs, groups, ungrouped, variants, favs)
    };

    let items: Vec<Value> = rows
        .iter()
        .map(|v| {
            let progress = match (v.pos, v.pdur) {
                (Some(p), Some(d)) if p > 0.0 => Some(json!({
                    "position": p, "duration": d, "updated_at": v.pupd
                })),
                _ => None,
            };
            json!({
                "id": v.id,
                "rel": v.rel,
                "title": v.title,
                "ext": v.ext,
                "size": v.size,
                "mtime": v.mtime,
                "duration": v.duration,
                "width": v.width,
                "height": v.height,
                "has_thumb": v.thumb != 0,
                "subtitles": subs.get(&v.id).cloned().unwrap_or_default(),
                "progress": progress,
                "group_id": v.gid,
                "variants": variants.get(&v.id).cloned().unwrap_or_default(),
                "remote": v.path.starts_with("s3://"),
                "description": v.description,
                "tags": if v.tags.is_empty() { Vec::<String>::new() } else { v.tags.split(',').filter(|s| !s.is_empty()).map(|s| s.to_string()).collect::<Vec<_>>() },
                "year": v.year,
                "favorite": favs.contains(&v.id),
                "poster_url": if v.poster_path.is_empty() { Value::Null } else { json!(format!("/api/videos/{}/poster?v={}", v.id, v.poster_ver)) },
                "series": v.series,
                "season": v.season,
                "episode": v.episode,
                "director": v.director,
                "actors": if v.actors.is_empty() { Vec::<String>::new() } else { v.actors.split(',').filter(|s| !s.is_empty()).map(|s| s.to_string()).collect::<Vec<_>>() },
                "rating": v.rating,
            })
        })
        .collect();
    let total = items.len();
    let (role, username): (&str, String) = match &actor {
        Actor::Admin => ("admin", "admin".to_string()),
        Actor::User { username, .. } => ("user", username.clone()),
    };
    let can_download = match &actor {
        Actor::Admin => true,
        Actor::User { id, .. } => {
            let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
            db.query_row("SELECT can_download FROM users WHERE id=?1", params![id], |r| r.get::<_, i64>(0))
                .unwrap_or(0) != 0
        }
    };
    let mut tag_count: HashMap<String, i64> = HashMap::new();
    for it in &items {
        if let Some(arr) = it.get("tags").and_then(|x| x.as_array()) {
            for t in arr {
                if let Some(s) = t.as_str() {
                    *tag_count.entry(s.to_string()).or_insert(0) += 1;
                }
            }
        }
    }
    let mut tc: Vec<(String, i64)> = tag_count.into_iter().collect();
    tc.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    tc.truncate(40);
    let tag_cloud: Vec<Value> = tc.into_iter().map(|(n, c)| json!({"name": n, "count": c})).collect();
    Json(json!({
        "total": total,
        "items": items,
        "name": current_site_name(&st),
        "scanned_at": now_secs(),
        "groups": groups,
        "ungrouped": ungrouped,
        "role": role,
        "username": username,
        "can_download": can_download,
        "tag_cloud": tag_cloud,
        "password_policy": match &actor {
            Actor::Admin => Value::Null,
            Actor::User { .. } => {
                let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
                policy_json(&policy_of(&db, uid))
            }
        },
    }))
}

async fn api_scan(
    State(st): State<AppState>,
    Extension(ci): Extension<ClientIp>,
) -> Json<Value> {
    let st2 = st.clone();
    match tokio::task::spawn_blocking(move || do_scan(&st2)).await {
        Ok(Ok(v)) => {
            audit_log(
                &st,
                &ci.0,
                "admin",
                "admin",
                "重新扫描",
                "",
                &format!(
                    "共 {} 个视频（新增 {}，更新 {}，移除 {}）",
                    v["total"], v["added"], v["updated"], v["removed"]
                ),
            );
            auto_enqueue_variants(&st).await;
            Json(v)
        }
        Ok(Err(e)) => {
            audit_log(&st, &ci.0, "admin", "admin", "重新扫描", "", &format!("失败：{e}"));
            Json(json!({"ok": false, "error": e}))
        }
        Err(e) => Json(json!({"ok": false, "error": e.to_string()})),
    }
}

fn parse_range(s: &str, total: u64) -> Option<(u64, u64)> {
    let s = s.trim();
    let s = s.strip_prefix("bytes=")?;
    let s = s.split(',').next()?.trim();
    let (a, b) = s.split_once('-')?;
    if a.is_empty() {
        let n: u64 = b.trim().parse().ok()?;
        if n == 0 {
            return None;
        }
        let start = total.saturating_sub(n);
        return Some((start, total.saturating_sub(1)));
    }
    let start: u64 = a.trim().parse().ok()?;
    if start >= total {
        return None;
    }
    let end = if b.trim().is_empty() {
        total - 1
    } else {
        b.trim().parse::<u64>().ok()?.min(total - 1)
    };
    if end < start {
        return None;
    }
    Some((start, end))
}

async fn stream_s3_video(
    st: &AppState,
    actor: &Actor,
    ci: &ClientIp,
    id: &str,
    vtitle: &str,
    vrel: &str,
    spath: &str,
    mime: &str,
    headers: &HeaderMap,
) -> Response {
    let (sid, key) = match parse_s3_path(spath) {
        Some(x) => x,
        None => return err_json(StatusCode::NOT_FOUND, "无效的对象路径"),
    };
    let (cfg_opt, size) = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let cfg = source_row_by_id(&db, sid).and_then(|s| s3_cfg_from(&s.config));
        let sz: i64 = db
            .query_row("SELECT COALESCE(size, 0) FROM videos WHERE id=?1", params![id], |r| r.get(0))
            .unwrap_or(0);
        (cfg, sz)
    };
    let cfg = match cfg_opt {
        Some(c) => c,
        None => return err_json(StatusCode::NOT_FOUND, "对象存储源不存在或配置不完整"),
    };
    let total = size.max(0) as u64;
    if total == 0 {
        return err_json(StatusCode::NOT_FOUND, "对象大小未知（为 0），请重新扫描").into_response();
    }
    let mut start = 0u64;
    let mut end = total - 1;
    let mut partial = false;
    if let Some(rh) = headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
    {
        match parse_range(&rh, total) {
            Some((s, e)) => {
                start = s;
                end = e;
                partial = true;
            }
            None => {
                return Response::builder()
                    .status(StatusCode::RANGE_NOT_SATISFIABLE)
                    .header(header::CONTENT_RANGE, format!("bytes */{total}"))
                    .body(Body::empty())
                    .unwrap();
            }
        }
    }
    if start == 0 {
        let (uname, role) = actor_name_role(actor);
        audit_log(
            st,
            &ci.0,
            &uname,
            role,
            "播放视频",
            vtitle,
            &format!("{id} · {vrel} · 对象存储"),
        );
        record_play(st, actor, &ci.0, id, 0);
    }
    // 预检对象存在（HEAD）
    {
        let c2 = cfg.clone();
        let k2 = key.clone();
        let code = tokio::task::spawn_blocking(move || s3_head_status(&c2, &k2))
            .await
            .unwrap_or(0);
        if code != 200 {
            return err_json(StatusCode::NOT_FOUND, "对象存储中未找到该视频对象（或对象存储不可用）");
        }
    }
    let len = end - start + 1;
    let mut cmd = s3_get_command(&cfg, &key, Some((start, end)));
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return err_json(StatusCode::INTERNAL_SERVER_ERROR, &format!("无法启动对象存储读取进程: {e}")),
    };
    let stdout = match child.stdout.take() {
        Some(s) => s,
        None => return err_json(StatusCode::INTERNAL_SERVER_ERROR, "对象存储读取进程无输出"),
    };
    tokio::spawn(async move {
        let _ = child.wait().await;
    });
    let stream = ReaderStream::with_capacity(stdout, 128 * 1024);
    let mut resp = Response::builder()
        .status(if partial {
            StatusCode::PARTIAL_CONTENT
        } else {
            StatusCode::OK
        })
        .header(header::CONTENT_TYPE, mime)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_LENGTH, len.to_string())
        .header(header::CACHE_CONTROL, "no-cache");
    if partial {
        resp = resp.header(
            header::CONTENT_RANGE,
            format!("bytes {start}-{end}/{total}"),
        );
    }
    resp.body(Body::from_stream(stream)).unwrap()
}

async fn api_stream(
    State(st): State<AppState>,
    Extension(actor): Extension<Actor>,
    Extension(ci): Extension<ClientIp>,
    Path(id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let row: Option<(String, String, Option<i64>, String, String)> = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        db.query_row(
            "SELECT path, ext, group_id, title, rel FROM videos WHERE id=?1",
            params![id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .ok()
    };
    let (vpath, vext, gid, vtitle, vrel) = match row {
        Some(r) => r,
        None => return err_json(StatusCode::NOT_FOUND, "视频不存在"),
    };
    if !can_view_video(&st, &actor, gid) {
        return err_json(StatusCode::NOT_FOUND, "视频不存在");
    }
    // ?q=清晰度短边像素（如 720/480/360）：有已就绪的转码版本时改取该版本，否则取原画
    let quality: i64 = q.get("q").and_then(|s| s.trim().parse::<i64>().ok()).unwrap_or(0);
    let (path, ext) = if quality > 0 {
        let vp: Option<(String, String, Option<i64>)> = {
            let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
            db.query_row(
                "SELECT path, status, size FROM video_variants WHERE video_id=?1 AND quality=?2",
                params![id, quality],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .ok()
        };
        match vp {
            Some((p, status, _)) if status == "ready" && FsPath::new(&p).is_file() => (p, "mp4".to_string()),
            _ => return err_json(StatusCode::NOT_FOUND, "该清晰度版本不存在或尚未生成完成"),
        }
    } else {
        (vpath, vext)
    };
    let mime = mime_for(&ext);
    if path.starts_with("s3://") {
        return stream_s3_video(&st, &actor, &ci, &id, &vtitle, &vrel, &path, mime, &headers).await;
    }
    let meta = match tokio::fs::metadata(&path).await {
        Ok(m) => m,
        Err(_) => return err_json(StatusCode::NOT_FOUND, "文件已不存在，请重新扫描"),
    };
    let total = meta.len();
    if total == 0 {
        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, mime)
            .body(Body::empty())
            .unwrap();
    }

    let mut start = 0u64;
    let mut end = total - 1;
    let mut partial = false;
    if let Some(rh) = headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
    {
        match parse_range(&rh, total) {
            Some((s, e)) => {
                start = s;
                end = e;
                partial = true;
            }
            None => {
                return Response::builder()
                    .status(StatusCode::RANGE_NOT_SATISFIABLE)
                    .header(header::CONTENT_RANGE, format!("bytes */{total}"))
                    .body(Body::empty())
                    .unwrap();
            }
        }
    }
    // 仅当从头开始取流（无 Range 或 start=0）记一条「播放视频」，避免拖动产生的 Range 请求刷屏
    if start == 0 {
        let (uname, role) = actor_name_role(&actor);
        audit_log(
            &st,
            &ci.0,
            &uname,
            role,
            "播放视频",
            &vtitle,
            &format!("{id} · {vrel}{}", if quality > 0 { format!(" · {quality}P") } else { String::new() }),
        );
        record_play(&st, &actor, &ci.0, &id, quality);
    }
    let len = end - start + 1;
    let mut file = match tokio::fs::File::open(&path).await {
        Ok(f) => f,
        Err(_) => return err_json(StatusCode::NOT_FOUND, "无法打开文件"),
    };
    if start > 0 && file.seek(std::io::SeekFrom::Start(start)).await.is_err() {
        return err_json(StatusCode::INTERNAL_SERVER_ERROR, "seek 失败");
    }
    let kbps = rate_limit_kbps(&st);
    let body = if kbps > 0 {
        throttled_body(st.clone(), file, len, kbps)
    } else {
        Body::from_stream(ReaderStream::with_capacity(file.take(len), 128 * 1024))
    };
    let mut resp = Response::builder()
        .status(if partial {
            StatusCode::PARTIAL_CONTENT
        } else {
            StatusCode::OK
        })
        .header(header::CONTENT_TYPE, mime)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_LENGTH, len.to_string())
        .header(header::CACHE_CONTROL, "no-cache");
    if partial {
        resp = resp.header(
            header::CONTENT_RANGE,
            format!("bytes {start}-{end}/{total}"),
        );
    }
    resp.body(body).unwrap()
}

fn jpeg_response(bytes: Vec<u8>) -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "image/jpeg")
        .header(header::CACHE_CONTROL, "public, max-age=604800")
        .body(Body::from(bytes))
        .unwrap()
}

async fn api_thumb(
    State(st): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let row: Option<(String, Option<f64>, Option<i64>)> = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        db.query_row(
            "SELECT path, duration, group_id FROM videos WHERE id=?1",
            params![id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .ok()
    };
    let (path, duration, gid) = match row {
        Some(r) => r,
        None => return err_json(StatusCode::NOT_FOUND, "视频不存在"),
    };
    if !can_view_video(&st, &actor, gid) {
        return err_json(StatusCode::NOT_FOUND, "视频不存在");
    }
    // ?at=<秒>：进度条悬停预览帧（按整秒缓存到 data/thumbs/preview/<id>/<sec>.jpg）
    if let Some(at_raw) = q.get("at") {
        if path.starts_with("s3://") {
            return err_json(StatusCode::NOT_FOUND, "对象存储视频不支持预览帧");
        }
        let at = at_raw.trim().parse::<f64>().unwrap_or(0.0).max(0.0);
        let at = match duration {
            Some(d) if d > 0.0 => at.min(d),
            _ => at.min(86400.0),
        };
        let sec = at.floor() as i64;
        let pdir = st.cfg.data.join("thumbs").join("preview").join(&id);
        let pfile = pdir.join(format!("{sec}.jpg"));
        if pfile.is_file() {
            if let Ok(bytes) = tokio::fs::read(&pfile).await {
                if bytes.len() > 100 {
                    return jpeg_response(bytes);
                }
            }
        }
        if !st.ffmpeg_ok {
            return err_json(StatusCode::NOT_FOUND, "ffmpeg 不可用，无法生成预览帧");
        }
        let permit = match st.thumb_sem.acquire().await {
            Ok(p) => p,
            Err(_) => return err_json(StatusCode::SERVICE_UNAVAILABLE, "缩略图队列不可用"),
        };
        let st2 = st.clone();
        let p2 = path.clone();
        let f2 = pfile.clone();
        let d2 = duration;
        let ok = tokio::task::spawn_blocking(move || {
            if let Some(parent) = f2.parent() {
                let _ = fs::create_dir_all(parent);
            }
            make_preview_frame(&st2.cfg.ffmpeg, FsPath::new(&p2), &f2, at, d2)
        })
        .await
        .unwrap_or(false);
        drop(permit);
        if ok {
            if let Ok(bytes) = tokio::fs::read(&pfile).await {
                if bytes.len() > 100 {
                    return jpeg_response(bytes);
                }
            }
        }
        return err_json(StatusCode::NOT_FOUND, "预览帧生成失败");
    }
    let thumb_path = st.cfg.data.join("thumbs").join(format!("{id}.jpg"));
    if thumb_path.exists() {
        if let Ok(bytes) = tokio::fs::read(&thumb_path).await {
            if bytes.len() > 100 {
                return jpeg_response(bytes);
            }
        }
    }
    if !st.ffmpeg_ok {
        return err_json(StatusCode::NOT_FOUND, "ffmpeg 不可用，无法生成缩略图");
    }
    let permit = match st.thumb_sem.acquire().await {
        Ok(p) => p,
        Err(_) => return err_json(StatusCode::SERVICE_UNAVAILABLE, "缩略图队列不可用"),
    };
    let st2 = st.clone();
    let id2 = id.clone();
    let path2 = path.clone();
    let tp2 = thumb_path.clone();
    let ok = tokio::task::spawn_blocking(move || {
        if tp2.exists() {
            return true;
        }
        if let Some(parent) = tp2.parent() {
            let _ = fs::create_dir_all(parent);
        }
        // 若 duration 未知，先探测一次
        let dur = match duration {
            Some(d) => Some(d),
            None => {
                let (d, w, h) = ffmpeg_probe(&st2.cfg.ffmpeg, FsPath::new(&path2));
                if d.is_some() || w.is_some() {
                    let db = st2.db.lock().unwrap_or_else(|p| p.into_inner());
                    let _ = db.execute(
                        "UPDATE videos SET duration=?2, width=?3, height=?4, probed=1 WHERE id=?1",
                        params![id2, d, w.map(|x| x as i64), h.map(|x| x as i64)],
                    );
                }
                d
            }
        };
        let ok = make_thumb(&st2.cfg.ffmpeg, FsPath::new(&path2), &tp2, dur);
        if ok {
            let db = st2.db.lock().unwrap_or_else(|p| p.into_inner());
            let _ = db.execute("UPDATE videos SET thumb=1 WHERE id=?1", params![id2]);
        }
        ok
    })
    .await
    .unwrap_or(false);
    drop(permit);
    if ok {
        if let Ok(bytes) = tokio::fs::read(&thumb_path).await {
            if bytes.len() > 100 {
                return jpeg_response(bytes);
            }
        }
    }
    err_json(StatusCode::NOT_FOUND, "缩略图生成失败")
}

async fn api_subtitle(
    State(st): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path((id, idx)): Path<(String, u32)>,
) -> Response {
    let row: Option<(String, String, Option<i64>)> = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        db.query_row(
            "SELECT s.path, s.ext, v.group_id FROM subtitles s JOIN videos v ON v.id = s.video_id WHERE s.video_id=?1 AND s.idx=?2",
            params![id, idx as i64],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .ok()
    };
    let (path, ext, gid) = match row {
        Some(r) => r,
        None => return err_json(StatusCode::NOT_FOUND, "字幕不存在"),
    };
    if !can_view_video(&st, &actor, gid) {
        return err_json(StatusCode::NOT_FOUND, "字幕不存在");
    }
    let bytes = match tokio::fs::read(&path).await {
        Ok(b) => b,
        Err(_) => return err_json(StatusCode::NOT_FOUND, "字幕文件缺失"),
    };
    let text = decode_text(&bytes);
    let vtt = match ext.as_str() {
        "vtt" => ensure_vtt(&text),
        "srt" => srt_to_vtt(&text),
        "ass" | "ssa" => ass_to_vtt(&text),
        _ => ensure_vtt(&text),
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/vtt; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-cache")
        .body(Body::from(vtt))
        .unwrap()
}

#[derive(Deserialize)]
struct ProgressBody {
    video_id: String,
    position: f64,
    duration: Option<f64>,
}

async fn progress_set(
    State(st): State<AppState>,
    Extension(actor): Extension<Actor>,
    headers: HeaderMap,
    Json(p): Json<ProgressBody>,
) -> Json<Value> {
    let vinfo: Option<(Option<i64>, String)> = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        db.query_row(
            "SELECT group_id, title FROM videos WHERE id=?1",
            params![p.video_id],
            |r| Ok((r.get::<_, Option<i64>>(0)?, r.get::<_, String>(1)?)),
        )
        .ok()
    };
    let (gid, vtitle) = match vinfo {
        Some((g, t)) => (Some(g), t),
        None => (None, String::new()),
    };
    let visible = match gid {
        Some(g) => can_view_video(&st, &actor, g),
        None => false,
    };
    if !visible {
        return Json(json!({"ok": false, "error": "视频不存在"}));
    }
    let dev = device_id(&headers);
    let now = now_secs();
    let pos = if p.position.is_finite() && p.position >= 0.0 {
        p.position
    } else {
        0.0
    };
    let dur = p.duration.filter(|d| d.is_finite() && *d > 0.0);
    // 观看进度达到 90% 记一次完播（按 日 × 用户 × 视频 聚合，同一视频每日最多记 1 条）
    let completed = match dur {
        Some(d) if d >= 1.0 && pos >= d * 0.9 => 1i64,
        _ => 0i64,
    };
    let (uname, role) = actor_name_role(&actor);
    let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
    let _ = db.execute(
        "INSERT INTO progress(device, video_id, position, duration, updated_at)
         VALUES (?1,?2,?3,?4,?5)
         ON CONFLICT(device, video_id) DO UPDATE SET
           position=excluded.position, duration=excluded.duration, updated_at=excluded.updated_at",
        params![dev, p.video_id, pos, p.duration, now],
    );
    // 运营统计：按日累计每位用户对每个视频的最大观看进度与完播标记
    let _ = db.execute(
        "INSERT INTO watch_stats(day, username, role, video_id, title, duration, max_pos, completed, updated_at)
         VALUES(strftime('%Y-%m-%d', ?1, 'unixepoch', 'localtime'), ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?1)
         ON CONFLICT(day, username, video_id) DO UPDATE SET
           role=excluded.role,
           title=CASE WHEN excluded.title!='' THEN excluded.title ELSE watch_stats.title END,
           duration=COALESCE(excluded.duration, watch_stats.duration),
           max_pos=MAX(watch_stats.max_pos, excluded.max_pos),
           completed=MAX(watch_stats.completed, excluded.completed),
           updated_at=excluded.updated_at",
        params![now, uname, role, p.video_id, vtitle, dur, pos, completed],
    );
    Json(json!({"ok": true}))
}

async fn progress_delete(
    State(st): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Json<Value> {
    let dev = device_id(&headers);
    let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
    let _ = db.execute(
        "DELETE FROM progress WHERE device=?1 AND video_id=?2",
        params![dev, id],
    );
    Json(json!({"ok": true}))
}

// ───────────────────────────── 后台管理 ─────────────────────────────

fn bearer(headers: &HeaderMap) -> Option<String> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

// 媒体元素（video / img / track）无法携带请求头，靠 HttpOnly Cookie 会话认证
fn cookie_token(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get(header::COOKIE)?.to_str().ok()?;
    for part in raw.split(';') {
        let p = part.trim();
        if let Some(v) = p.strip_prefix("vh_session=") {
            if !v.is_empty() {
                return Some(v.to_string());
            }
        }
    }
    None
}

fn request_token(headers: &HeaderMap) -> Option<String> {
    bearer(headers).or_else(|| cookie_token(headers))
}

fn session_cookie(token: &str, secure: bool) -> String {
    format!(
        "vh_session={token}; Path=/; HttpOnly; SameSite=Lax; Max-Age=2592000{}",
        if secure { "; Secure" } else { "" }
    )
}

fn clear_cookie(secure: bool) -> String {
    format!(
        "vh_session=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0{}",
        if secure { "; Secure" } else { "" }
    )
}

fn add_set_cookie(mut resp: Response, value: &str) -> Response {
    if let Ok(v) = header::HeaderValue::from_str(value) {
        resp.headers_mut().insert(header::SET_COOKIE, v);
    }
    resp
}

fn ct_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut d = 0u8;
    for i in 0..a.len() {
        d |= a[i] ^ b[i];
    }
    d == 0
}

fn random_token() -> String {
    let mut buf = [0u8; 24];
    let mut ok = false;
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        use std::io::Read;
        ok = f.read_exact(&mut buf).is_ok();
    }
    if !ok {
        let seed = format!("{}-{}-{}", now_secs(), std::process::id(), 0x9e3779b97f4a7c15u64);
        let h = fnv1a(&seed);
        for (i, b) in buf.iter_mut().enumerate() {
            *b = (h >> ((i % 8) * 8)) as u8;
        }
    }
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

#[derive(Clone, Debug)]
enum Actor {
    Admin,
    User { id: i64, username: String },
}

impl Actor {
    fn is_admin(&self) -> bool {
        matches!(self, Actor::Admin)
    }
    fn user_id(&self) -> Option<i64> {
        match self {
            Actor::User { id, .. } => Some(*id),
            _ => None,
        }
    }
}

// 分组授权位：1 查看/播放，2 上传，4 管理组内视频（删除）
const P_VIEW: i64 = 1;
const P_UPLOAD: i64 = 2;
const P_MANAGE: i64 = 4;
const P_ALL: i64 = 7;

fn group_perms(st: &AppState, uid: i64, gid: i64) -> i64 {
    let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
    db.query_row(
        "SELECT perms FROM user_groups WHERE user_id=?1 AND group_id=?2",
        params![uid, gid],
        |r| r.get::<_, i64>(0),
    )
    .unwrap_or(0)
}

fn actor_group_perms(st: &AppState, actor: &Actor, gid: Option<i64>) -> i64 {
    if actor.is_admin() {
        return P_ALL;
    }
    match (actor.user_id(), gid) {
        (Some(uid), Some(g)) => group_perms(st, uid, g),
        _ => 0,
    }
}

fn can_view_video(st: &AppState, actor: &Actor, gid: Option<i64>) -> bool {
    actor_group_perms(st, actor, gid) & P_VIEW != 0
}

fn session_actor(st: &AppState, token: &str) -> Option<Actor> {
    let row: Option<(String, Option<i64>, i64)> = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        db.query_row(
            "SELECT role, user_id, created_at FROM sessions WHERE token=?1",
            params![token],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .ok()
    };
    let (role, user_id, created) = row?;
    if now_secs() - created >= 30 * 86400 {
        return None;
    }
    if role == "admin" {
        return Some(Actor::Admin);
    }
    let uid = user_id?;
    // 账号被禁用后，既有会话立即失效
    let row: Option<(String, i64)> = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        db.query_row("SELECT username, COALESCE(disabled,0) FROM users WHERE id=?1", params![uid], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .ok()
    };
    let (u, disabled) = row?;
    if disabled != 0 {
        return None;
    }
    Some(Actor::User { id: uid, username: u })
}

/// 解析 Bearer / Cookie 令牌：`vh_` 前缀视为 API 令牌（管理员级，用于脚本/自动化），否则按登录会话处理
fn resolve_token(st: &AppState, token: &str) -> Option<Actor> {
    if token.starts_with("vh_") {
        let h = sha256_hex(token.as_bytes());
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let row: Option<(i64, i64)> = db
            .query_row(
                "SELECT id, last_used_at FROM api_tokens WHERE token_hash=?1 AND revoked=0",
                params![h],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .ok();
        if let Some((id, last)) = row {
            let now = now_secs();
            if now - last > 60 {
                let _ = db.execute("UPDATE api_tokens SET last_used_at=?2 WHERE id=?1", params![id, now]);
            }
            return Some(Actor::Admin);
        }
        return None;
    }
    session_actor(st, token)
}

async fn auth_any(State(st): State<AppState>, mut req: Request, next: Next) -> Response {
    let actor = request_token(req.headers()).and_then(|t| resolve_token(&st, &t));
    match actor {
        Some(a) => {
            // 密码过期拦截：普通用户仅允许「修改密码」与「退出登录」，其余接口返回 403
            if let Actor::User { id, .. } = &a {
                let path = req.uri().path().to_string();
                let method = req.method().as_str().to_string();
                let allowed = (path == "/api/me/password" && method == "PUT")
                    || (path == "/api/logout" && method == "POST");
                if !allowed {
                    let expired = {
                        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
                        password_expired(&db, *id)
                    };
                    if expired {
                        return err_json(StatusCode::FORBIDDEN, "密码已过期，请先修改密码");
                    }
                }
            }
            req.extensions_mut().insert(a);
            next.run(req).await
        }
        None => err_json(StatusCode::UNAUTHORIZED, "未登录或会话已过期"),
    }
}

async fn auth_admin(State(st): State<AppState>, mut req: Request, next: Next) -> Response {
    let actor = request_token(req.headers()).and_then(|t| resolve_token(&st, &t));
    match actor {
        Some(a) if a.is_admin() => {
            req.extensions_mut().insert(a);
            next.run(req).await
        }
        Some(_) => err_json(StatusCode::FORBIDDEN, "需要管理员权限"),
        None => err_json(StatusCode::UNAUTHORIZED, "未登录或会话已过期"),
    }
}

// ───────────────────────────── 客户端 IP / 审计日志 / IP 归属地 ─────────────────────────────

#[derive(Clone, Debug)]
struct ClientIp(String);

fn header_ip(headers: &HeaderMap) -> Option<String> {
    headers
        .get("x-real-ip")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            headers
                .get("x-forwarded-for")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.split(',').next())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
}

fn normalize_ip(ip: IpAddr) -> String {
    match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => v4.to_string(),
            None => v6.to_string(),
        },
        IpAddr::V4(v4) => v4.to_string(),
    }
}

/// 记录真实客户端 IP：直连取 TCP 源地址；源地址是本机回环（如 nginx 反代）时取 X-Real-IP / X-Forwarded-For
async fn client_ip_mw(mut req: Request, next: Next) -> Response {
    let ci_ip = req.extensions().get::<ConnectInfo<SocketAddr>>().map(|ci| ci.0.ip());
    let mut via_proxy_tls = false;
    let ip = match ci_ip {
        Some(ip) if ip.is_loopback() => {
            if req
                .headers()
                .get("x-forwarded-proto")
                .and_then(|v| v.to_str().ok())
                .map(|s| s.eq_ignore_ascii_case("https"))
                .unwrap_or(false)
            {
                via_proxy_tls = true;
            }
            header_ip(req.headers()).unwrap_or_else(|| normalize_ip(ip))
        }
        Some(ip) => normalize_ip(ip),
        None => header_ip(req.headers()).unwrap_or_else(|| "unknown".into()),
    };
    req.extensions_mut().insert(ClientIp(ip));
    if via_proxy_tls {
        req.extensions_mut().insert(HttpsFlag);
    }
    next.run(req).await
}

/// 标记“本次请求经由 HTTPS 到达”（TLS 监听器中间件 / 受信反代 X-Forwarded-Proto: https）
#[derive(Clone)]
struct HttpsFlag;

async fn mark_https(mut req: Request, next: Next) -> Response {
    req.extensions_mut().insert(HttpsFlag);
    next.run(req).await
}

/// 全局安全响应头（CSP / 点击劫持 / MIME 嗅探 / 引用泄露 / 权限策略；HTTPS 下追加 HSTS）
async fn security_headers(req: Request, next: Next) -> Response {
    let is_https = req.extensions().get::<HttpsFlag>().is_some();
    let mut resp = next.run(req).await;
    let h = resp.headers_mut();
    let hs: [(&str, &str); 5] = [
        ("x-content-type-options", "nosniff"),
        ("x-frame-options", "DENY"),
        ("referrer-policy", "no-referrer"),
        (
            "permissions-policy",
            "camera=(), microphone=(), geolocation=(), payment=(), usb=()",
        ),
        (
            "content-security-policy",
            "default-src 'self'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; media-src 'self' blob:; connect-src 'self'; font-src 'self' data:; worker-src 'self'; manifest-src 'self'; frame-ancestors 'none'; base-uri 'self'; form-action 'self'; object-src 'none'",
        ),
    ];
    for (k, v) in hs {
        if let Ok(val) = HeaderValue::from_str(v) {
            h.insert(k, val);
        }
    }
    if is_https {
        if let Ok(val) = HeaderValue::from_str("max-age=31536000") {
            h.insert("strict-transport-security", val);
        }
    }
    resp
}

/// CSRF 防护：写操作（POST/PUT/PATCH/DELETE）校验 Origin / Sec-Fetch-Site 必须同源
/// （非浏览器客户端不发这些头，放行；跨站浏览器请求会被拒绝）
async fn csrf_guard(req: Request, next: Next) -> Response {
    let is_write = matches!(
        *req.method(),
        Method::POST | Method::PUT | Method::PATCH | Method::DELETE
    );
    if is_write {
        if let Some(site) = req.headers().get("sec-fetch-site").and_then(|v| v.to_str().ok()) {
            if site != "same-origin" && site != "none" {
                return err_json(StatusCode::FORBIDDEN, "跨站请求被拒绝");
            }
        }
        if let Some(origin) = req.headers().get("origin").and_then(|v| v.to_str().ok()) {
            let org_host = origin
                .splitn(2, "://")
                .nth(1)
                .unwrap_or("")
                .trim_end_matches('/');
            let req_host = req
                .headers()
                .get("host")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            if req_host.is_empty() || !org_host.eq_ignore_ascii_case(req_host) {
                return err_json(StatusCode::FORBIDDEN, "跨站请求被拒绝（Origin 不匹配）");
            }
        }
    }
    next.run(req).await
}

fn local_ip_region(ip: &str) -> Option<&'static str> {
    let addr: IpAddr = ip.parse().ok()?;
    match addr {
        IpAddr::V4(v4) => {
            if v4.is_loopback() {
                return Some("本机");
            }
            if v4.is_private() || (v4.octets()[0] == 100 && (v4.octets()[1] & 0xc0) == 64) {
                return Some("局域网（内网）");
            }
            if v4.is_link_local() {
                return Some("链路本地");
            }
            None
        }
        IpAddr::V6(v6) => {
            if v6.is_loopback() {
                return Some("本机");
            }
            let seg = v6.segments();
            if (seg[0] & 0xfe00) == 0xfc00 {
                return Some("局域网（内网）");
            }
            if (seg[0] & 0xffc0) == 0xfe80 {
                return Some("链路本地");
            }
            None
        }
    }
}

fn curl_get_text(url: &str, max_secs: &str) -> Option<String> {
    let out = std::process::Command::new("curl")
        .args(["-sS", "--max-time", max_secs, url])
        .output()
        .ok()?;
    if !out.status.success() || out.stdout.is_empty() {
        return None;
    }
    // 国内接口（百度/太平洋）为 GBK；GB18030 兼容 ASCII 的 JSON 结构
    let (cow, _, _) = encoding_rs::GB18030.decode(&out.stdout);
    Some(cow.into_owned())
}

/// 公网 IP 归属地：百度 opendata → 太平洋电脑网 whois → ip.sb（英文兜底）
fn lookup_ip_online(ip: &str) -> Option<String> {
    if let Some(t) = curl_get_text(
        &format!("https://opendata.baidu.com/api.php?query={ip}&resource_id=6006&format=json"),
        "3",
    ) {
        if let Ok(v) = serde_json::from_str::<Value>(&t) {
            if let Some(loc) = v
                .get("data")
                .and_then(|d| d.get(0))
                .and_then(|d| d.get("location"))
                .and_then(|x| x.as_str())
            {
                let loc = loc.trim();
                if !loc.is_empty() {
                    return Some(loc.to_string());
                }
            }
        }
    }
    if let Some(t) = curl_get_text(
        &format!("https://whois.pconline.com.cn/ipJson.jsp?ip={ip}&json=true"),
        "3",
    ) {
        if let (Some(a), Some(b)) = (t.find('{'), t.rfind('}')) {
            if b > a {
                if let Ok(v) = serde_json::from_str::<Value>(&t[a..=b]) {
                    let pro = v.get("pro").and_then(|x| x.as_str()).unwrap_or("").trim();
                    let city = v.get("city").and_then(|x| x.as_str()).unwrap_or("").trim();
                    let addr = v.get("addr").and_then(|x| x.as_str()).unwrap_or("").trim();
                    if !pro.is_empty() {
                        return Some(format!("{pro}{city}"));
                    }
                    if !addr.is_empty() {
                        return Some(addr.to_string());
                    }
                }
            }
        }
    }
    if let Some(t) = curl_get_text(&format!("https://api.ip.sb/geoip/{ip}"), "3") {
        if let Ok(v) = serde_json::from_str::<Value>(&t) {
            let country = v.get("country").and_then(|x| x.as_str()).unwrap_or("");
            let region = v.get("region").and_then(|x| x.as_str()).unwrap_or("");
            let city = v.get("city").and_then(|x| x.as_str()).unwrap_or("");
            let s = [country, region, city]
                .iter()
                .filter(|x| !x.is_empty())
                .cloned()
                .collect::<Vec<_>>()
                .join(" ");
            if !s.is_empty() {
                return Some(s);
            }
        }
    }
    None
}

/// IP 归属地：内网走本地规则；公网查询带 7 天缓存（失败也缓存 7 天避免重复超时）
fn region_for_ip(st: &AppState, ip: &str) -> String {
    if ip.is_empty() || ip == "unknown" {
        return String::new();
    }
    if let Some(r) = local_ip_region(ip) {
        return r.to_string();
    }
    let cached: Option<(String, i64)> = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        db.query_row(
            "SELECT region, updated_at FROM ip_geo WHERE ip=?1",
            params![ip],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .ok()
    };
    if let Some((r, ts)) = cached {
        if now_secs() - ts < 7 * 86400 {
            return if r.is_empty() { "未知".into() } else { r };
        }
    }
    let r = lookup_ip_online(ip).unwrap_or_default();
    {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let _ = db.execute(
            "INSERT OR REPLACE INTO ip_geo(ip, region, updated_at) VALUES(?1, ?2, ?3)",
            params![ip, r, now_secs()],
        );
    }
    if r.is_empty() {
        "未知".into()
    } else {
        r
    }
}

/// 写入一条审计日志（异步落库，不阻塞请求、不持锁）；ip 为空则不做归属地查询（系统事件）
fn audit_log(st: &AppState, ip: &str, username: &str, role: &str, action: &str, target: &str, detail: &str) {
    let st = st.clone();
    let ip = ip.to_string();
    let username: String = username.chars().take(64).collect();
    let role = role.to_string();
    let action: String = action.chars().take(40).collect();
    let target: String = target.chars().take(160).collect();
    let detail: String = detail.chars().take(800).collect();
    tokio::spawn(async move {
        let st2 = st.clone();
        let ip2 = ip.clone();
        let region = if ip.is_empty() {
            String::new()
        } else {
            tokio::task::spawn_blocking(move || region_for_ip(&st2, &ip2))
                .await
                .unwrap_or_default()
        };
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let _ = db.execute(
            "INSERT INTO audit_logs(ts, username, role, action, target, detail, ip, region) VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
            params![now_secs(), username, role, action, target, detail, ip, region],
        );
    });
}

/// 记录一次「从头开始播放」的事件（运营统计用；与「播放视频」审计同时触发）
fn record_play(st: &AppState, actor: &Actor, ip: &str, video_id: &str, quality: i64) {
    let (uname, role) = actor_name_role(actor);
    let uid = actor.user_id();
    let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
    let (title, gid): (String, Option<i64>) = db
        .query_row(
            "SELECT title, group_id FROM videos WHERE id=?1",
            params![video_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap_or((String::new(), None));
    let _ = db.execute(
        "INSERT INTO play_events(ts, user_id, username, role, video_id, title, group_id, quality, ip)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
        params![now_secs(), uid, uname, role, video_id, title, gid, quality, ip],
    );
}

fn actor_name_role(actor: &Actor) -> (String, &'static str) {
    match actor {
        Actor::Admin => ("admin".into(), "admin"),
        Actor::User { username, .. } => (username.clone(), "user"),
    }
}

fn group_name_of(st: &AppState, gid: Option<i64>) -> String {
    match gid {
        Some(g) => {
            let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
            db.query_row("SELECT name FROM groups WHERE id=?1", params![g], |r| r.get::<_, String>(0))
                .unwrap_or_else(|_| format!("分组{g}"))
        }
        None => "未分组".into(),
    }
}

#[derive(Deserialize)]
struct AuditQuery {
    limit: Option<i64>,
    offset: Option<i64>,
    action: Option<String>,
    username: Option<String>,
    q: Option<String>,
    /// 时间范围（unix 秒，含端点）
    from: Option<i64>,
    to: Option<i64>,
}

// ───────────────────────────── 消息系统（公告 / 下载权限申请与审核） ─────────────────────────────

fn char_len(s: &str) -> usize {
    s.chars().count()
}

fn user_can_download(db: &Connection, uid: i64) -> bool {
    db.query_row(
        "SELECT can_download FROM users WHERE id=?1",
        params![uid],
        |r| r.get::<_, i64>(0),
    )
    .unwrap_or(0)
        != 0
}

fn user_unread(db: &Connection, is_admin: bool, uid: i64) -> i64 {
    if is_admin {
        db.query_row(
            "SELECT COUNT(*) FROM download_requests WHERE status='pending'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap_or(0)
    } else {
        let ann: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM announcements a WHERE NOT EXISTS
                    (SELECT 1 FROM announcement_reads r WHERE r.announcement_id=a.id AND r.user_id=?1)",
                params![uid],
                |r| r.get::<_, i64>(0),
            )
            .unwrap_or(0);
        let res: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM download_requests WHERE user_id=?1 AND status!='pending' AND seen=0",
                params![uid],
                |r| r.get::<_, i64>(0),
            )
            .unwrap_or(0);
        ann + res
    }
}

type ReqRow = (
    i64,
    i64,
    String,
    String,
    String,
    i64,
    Option<i64>,
    Option<String>,
    String,
    i64,
);

async fn api_messages(State(st): State<AppState>, Extension(actor): Extension<Actor>) -> Json<Value> {
    let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
    let is_admin = actor.is_admin();
    let uid = actor.user_id().unwrap_or(0);
    let admin_flag: i64 = if is_admin { 1 } else { 0 };

    let mut announcements: Vec<Value> = Vec::new();
    if let Ok(mut stmt) = db.prepare(
        "SELECT a.id, a.title, a.body, a.created_at, a.created_by,
                CASE WHEN ?1 = 1 THEN 1 ELSE COALESCE((SELECT 1 FROM announcement_reads r
                    WHERE r.announcement_id=a.id AND r.user_id=?2), 0) END,
                (SELECT COUNT(*) FROM announcement_reads r2 JOIN users u ON u.id=r2.user_id
                    WHERE r2.announcement_id=a.id),
                (SELECT COUNT(*) FROM users)
         FROM announcements a ORDER BY a.id DESC LIMIT 200",
    ) {
        if let Ok(iter) = stmt.query_map(params![admin_flag, uid], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, i64>(5)?,
                r.get::<_, i64>(6)?,
                r.get::<_, i64>(7)?,
            ))
        }) {
            for (id, title, body, created_at, created_by, read, read_count, total_users) in iter.flatten() {
                announcements.push(json!({
                    "id": id, "title": title, "body": body, "created_at": created_at,
                    "created_by": created_by, "read": read != 0,
                    "read_count": read_count, "total_users": total_users
                }));
            }
        }
    }

    let mut reqs: Vec<ReqRow> = Vec::new();
    if is_admin {
        if let Ok(mut stmt) = db.prepare(
            "SELECT id, user_id, username, reason, status, created_at, reviewed_at, reviewed_by, review_note, seen
             FROM download_requests ORDER BY CASE WHEN status='pending' THEN 0 ELSE 1 END, id DESC LIMIT 100",
        ) {
            if let Ok(iter) = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, i64>(5)?,
                    r.get::<_, Option<i64>>(6)?,
                    r.get::<_, Option<String>>(7)?,
                    r.get::<_, String>(8)?,
                    r.get::<_, i64>(9)?,
                ))
            }) {
                for row in iter.flatten() {
                    reqs.push(row);
                }
            }
        }
    } else if let Ok(mut stmt) = db.prepare(
        "SELECT id, user_id, username, reason, status, created_at, reviewed_at, reviewed_by, review_note, seen
         FROM download_requests WHERE user_id=?1 ORDER BY id DESC LIMIT 50",
    ) {
        if let Ok(iter) = stmt.query_map(params![uid], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, i64>(5)?,
                r.get::<_, Option<i64>>(6)?,
                r.get::<_, Option<String>>(7)?,
                r.get::<_, String>(8)?,
                r.get::<_, i64>(9)?,
            ))
        }) {
            for row in iter.flatten() {
                reqs.push(row);
            }
        }
    }

    let mut requests: Vec<Value> = Vec::new();
    for (id, user_id, username, reason, status, created_at, reviewed_at, reviewed_by, review_note, seen) in reqs {
        requests.push(json!({
            "id": id, "user_id": user_id, "username": username, "reason": reason, "status": status,
            "created_at": created_at, "reviewed_at": reviewed_at, "reviewed_by": reviewed_by,
            "review_note": review_note, "seen": seen != 0
        }));
    }
    let pending_request = db
        .query_row(
            "SELECT COUNT(*) FROM download_requests WHERE user_id=?1 AND status='pending'",
            params![uid],
            |r| r.get::<_, i64>(0),
        )
        .unwrap_or(0)
        > 0;
    let pending_count: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM download_requests WHERE status='pending'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap_or(0);
    let can_download = if is_admin { true } else { user_can_download(&db, uid) };
    let unread = user_unread(&db, is_admin, uid);
    Json(json!({
        "role": if is_admin { "admin" } else { "user" },
        "unread": unread,
        "can_download": can_download,
        "pending_request": pending_request,
        "pending_count": pending_count,
        "announcements": announcements,
        "requests": requests,
    }))
}

#[derive(Deserialize)]
struct MsgReadBody {
    #[serde(default)]
    ids: Option<Vec<i64>>,
    #[serde(default)]
    all: Option<bool>,
}

async fn api_messages_read(
    State(st): State<AppState>,
    Extension(actor): Extension<Actor>,
    Json(b): Json<MsgReadBody>,
) -> Json<Value> {
    let is_admin = actor.is_admin();
    let uid = actor.user_id().unwrap_or(0);
    let unread = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(u) = actor.user_id() {
            let now = now_secs();
            if b.all.unwrap_or(false) {
                let _ = db.execute(
                    "INSERT OR IGNORE INTO announcement_reads(announcement_id, user_id, read_at)
                     SELECT id, ?1, ?2 FROM announcements",
                    params![u, now],
                );
            } else if let Some(ids) = &b.ids {
                for id in ids {
                    let exists: bool = db
                        .query_row("SELECT 1 FROM announcements WHERE id=?1", params![id], |_| Ok(true))
                        .unwrap_or(false);
                    if exists {
                        let _ = db.execute(
                            "INSERT OR IGNORE INTO announcement_reads(announcement_id, user_id, read_at) VALUES(?1,?2,?3)",
                            params![id, u, now],
                        );
                    }
                }
            }
        }
        user_unread(&db, is_admin, uid)
    };
    Json(json!({ "ok": true, "unread": unread }))
}

async fn api_messages_seen(State(st): State<AppState>, Extension(actor): Extension<Actor>) -> Json<Value> {
    let is_admin = actor.is_admin();
    let uid = actor.user_id().unwrap_or(0);
    let unread = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(u) = actor.user_id() {
            let _ = db.execute(
                "UPDATE download_requests SET seen=1 WHERE user_id=?1 AND status!='pending'",
                params![u],
            );
        }
        user_unread(&db, is_admin, uid)
    };
    Json(json!({ "ok": true, "unread": unread }))
}

#[derive(Deserialize)]
struct DownloadReqBody {
    #[serde(default)]
    reason: Option<String>,
}

async fn api_download_request_create(
    State(st): State<AppState>,
    Extension(actor): Extension<Actor>,
    Extension(ci): Extension<ClientIp>,
    Json(b): Json<DownloadReqBody>,
) -> Response {
    let (uid, uname) = match &actor {
        Actor::Admin => return err_json(StatusCode::BAD_REQUEST, "管理员默认拥有下载权限，无需申请"),
        Actor::User { id, username } => (*id, username.clone()),
    };
    let reason = b.reason.unwrap_or_default().trim().to_string();
    if char_len(&reason) > 200 {
        return err_json(StatusCode::BAD_REQUEST, "申请说明最多 200 字");
    }
    {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        if user_can_download(&db, uid) {
            return err_json(StatusCode::BAD_REQUEST, "你已拥有下载权限，无需申请");
        }
        let pending: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM download_requests WHERE user_id=?1 AND status='pending'",
                params![uid],
                |r| r.get(0),
            )
            .unwrap_or(0);
        if pending > 0 {
            return err_json(StatusCode::BAD_REQUEST, "你已有一条待审核的申请，请等待管理员处理");
        }
        if let Err(e) = db.execute(
            "INSERT INTO download_requests(user_id, username, reason, status, created_at) VALUES(?1,?2,?3,'pending',?4)",
            params![uid, uname, reason, now_secs()],
        ) {
            return err_json(StatusCode::INTERNAL_SERVER_ERROR, &format!("提交失败: {e}"));
        }
    }
    let det: &str = if reason.is_empty() { "未填写说明" } else { reason.as_str() };
    audit_log(&st, &ci.0, &uname, "user", "申请下载权限", &uname, det);
    Json(json!({ "ok": true })).into_response()
}

#[derive(Deserialize)]
struct AnnouncementBody {
    #[serde(default)]
    title: String,
    #[serde(default)]
    body: String,
}

async fn admin_announcement_create(
    State(st): State<AppState>,
    Extension(ci): Extension<ClientIp>,
    Json(b): Json<AnnouncementBody>,
) -> Response {
    let title = b.title.trim().to_string();
    let body = b.body.trim().to_string();
    if title.is_empty() || char_len(&title) > 60 {
        return err_json(StatusCode::BAD_REQUEST, "公告标题需为 1–60 字");
    }
    if body.is_empty() || char_len(&body) > 2000 {
        return err_json(StatusCode::BAD_REQUEST, "公告正文需为 1–2000 字");
    }
    let id = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let _ = db.execute(
            "INSERT INTO announcements(title, body, created_at, created_by) VALUES(?1,?2,?3,'admin')",
            params![title, body, now_secs()],
        );
        db.last_insert_rowid()
    };
    let excerpt: String = body.chars().take(80).collect();
    audit_log(&st, &ci.0, "admin", "admin", "发布公告", &title, &excerpt);
    Json(json!({ "ok": true, "id": id })).into_response()
}

async fn admin_announcement_delete(
    State(st): State<AppState>,
    Extension(ci): Extension<ClientIp>,
    Path(id): Path<i64>,
) -> Response {
    let title: Option<String> = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let t: Option<String> = db
            .query_row("SELECT title FROM announcements WHERE id=?1", params![id], |r| r.get(0))
            .ok();
        if t.is_some() {
            let _ = db.execute("DELETE FROM announcements WHERE id=?1", params![id]);
            let _ = db.execute("DELETE FROM announcement_reads WHERE announcement_id=?1", params![id]);
        }
        t
    };
    match title {
        Some(t) => {
            audit_log(&st, &ci.0, "admin", "admin", "删除公告", &t, &format!("公告 #{id}"));
            Json(json!({ "ok": true })).into_response()
        }
        None => err_json(StatusCode::NOT_FOUND, "公告不存在"),
    }
}

#[derive(Deserialize)]
struct ReviewBody {
    approve: bool,
    #[serde(default)]
    note: Option<String>,
}

async fn admin_download_request_review(
    State(st): State<AppState>,
    Extension(ci): Extension<ClientIp>,
    Path(id): Path<i64>,
    Json(b): Json<ReviewBody>,
) -> Response {
    let note = b.note.unwrap_or_default().trim().to_string();
    if char_len(&note) > 200 {
        return err_json(StatusCode::BAD_REQUEST, "审核备注最多 200 字");
    }
    let row: Option<(i64, String, String, String)> = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        db.query_row(
            "SELECT user_id, username, status, reason FROM download_requests WHERE id=?1",
            params![id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .ok()
    };
    let (uid, uname, status, reason) = match row {
        Some(x) => x,
        None => return err_json(StatusCode::NOT_FOUND, "申请不存在"),
    };
    if status != "pending" {
        return err_json(StatusCode::CONFLICT, "该申请已处理，不能重复审核");
    }
    let new_status = if b.approve { "approved" } else { "rejected" };
    {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let _ = db.execute(
            "UPDATE download_requests SET status=?2, reviewed_at=?3, reviewed_by='admin', review_note=?4, seen=0 WHERE id=?1",
            params![id, new_status, now_secs(), note],
        );
        if b.approve {
            let _ = db.execute("UPDATE users SET can_download=1 WHERE id=?1", params![uid]);
        }
    }
    let detail = format!(
        "{} · 申请说明：{} · 备注：{}",
        if b.approve { "同意（已开通下载权限）" } else { "拒绝" },
        if reason.is_empty() { "无" } else { reason.as_str() },
        if note.is_empty() { "无" } else { note.as_str() }
    );
    audit_log(&st, &ci.0, "admin", "admin", "审核下载申请", &uname, &detail);
    Json(json!({ "ok": true, "status": new_status })).into_response()
}

#[derive(Deserialize)]
struct UserDownloadBody {
    can_download: bool,
}

async fn admin_user_download(
    State(st): State<AppState>,
    Extension(ci): Extension<ClientIp>,
    Path(id): Path<i64>,
    Json(b): Json<UserDownloadBody>,
) -> Response {
    let uname: Option<String> = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let u: Option<String> = db
            .query_row("SELECT username FROM users WHERE id=?1", params![id], |r| r.get(0))
            .ok();
        if u.is_some() {
            let _ = db.execute(
                "UPDATE users SET can_download=?2 WHERE id=?1",
                params![id, if b.can_download { 1 } else { 0 }],
            );
        }
        u
    };
    match uname {
        Some(name) => {
            audit_log(
                &st,
                &ci.0,
                "admin",
                "admin",
                "修改下载权限",
                &name,
                if b.can_download { "手动开通下载权限" } else { "手动撤销下载权限" },
            );
            Json(json!({ "ok": true, "can_download": b.can_download })).into_response()
        }
        None => err_json(StatusCode::NOT_FOUND, "用户不存在"),
    }
}

/// 拼审计筛选条件（动作 / 用户名 / 关键词 / 时间范围），参数按顺序压入 pv
fn audit_where(q: &AuditQuery, pv: &mut Vec<SqlValue>) -> String {
    let mut where_sql = String::from(" WHERE 1=1");
    if let Some(a) = q.action.as_deref().map(|s| s.trim()).filter(|s| !s.is_empty()) {
        where_sql.push_str(" AND action = ?");
        pv.push(SqlValue::Text(a.to_string()));
    }
    if let Some(u) = q.username.as_deref().map(|s| s.trim()).filter(|s| !s.is_empty()) {
        where_sql.push_str(" AND username LIKE ?");
        pv.push(SqlValue::Text(format!("%{u}%")));
    }
    if let Some(kw) = q.q.as_deref().map(|s| s.trim()).filter(|s| !s.is_empty()) {
        where_sql.push_str(
            " AND (detail LIKE ? OR target LIKE ? OR ip LIKE ? OR region LIKE ? OR username LIKE ? OR action LIKE ?)",
        );
        let like = format!("%{kw}%");
        for _ in 0..6 {
            pv.push(SqlValue::Text(like.clone()));
        }
    }
    if let Some(f) = q.from.filter(|v| *v > 0) {
        where_sql.push_str(" AND ts >= ?");
        pv.push(SqlValue::Integer(f));
    }
    if let Some(t) = q.to.filter(|v| *v > 0) {
        where_sql.push_str(" AND ts <= ?");
        pv.push(SqlValue::Integer(t));
    }
    where_sql
}

async fn admin_audit_list(State(st): State<AppState>, Query(q): Query<AuditQuery>) -> Json<Value> {
    let limit = q.limit.unwrap_or(100).clamp(1, 500);
    let offset = q.offset.unwrap_or(0).max(0);
    let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
    let mut pv: Vec<SqlValue> = Vec::new();
    let where_sql = audit_where(&q, &mut pv);
    let total: i64 = db
        .query_row(
            &format!("SELECT COUNT(*) FROM audit_logs{where_sql}"),
            rusqlite::params_from_iter(pv.iter()),
            |r| r.get(0),
        )
        .unwrap_or(0);
    let mut pv2 = pv;
    pv2.push(SqlValue::Integer(limit));
    pv2.push(SqlValue::Integer(offset));
    let mut items: Vec<Value> = Vec::new();
    if let Ok(mut stmt) = db.prepare(&format!(
        "SELECT id, ts, username, role, action, target, detail, ip, region FROM audit_logs{where_sql} ORDER BY id DESC LIMIT ? OFFSET ?"
    )) {
        if let Ok(iter) = stmt.query_map(rusqlite::params_from_iter(pv2.iter()), |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, String>(6)?,
                r.get::<_, String>(7)?,
                r.get::<_, String>(8)?,
            ))
        }) {
            for (id, ts, username, role, action, target, detail, ip, region) in iter.flatten() {
                items.push(json!({
                    "id": id, "ts": ts, "username": username, "role": role, "action": action,
                    "target": target, "detail": detail, "ip": ip, "region": region
                }));
            }
        }
    }
    Json(json!({ "total": total, "limit": limit, "offset": offset, "items": items }))
}

/// CSV 单元格：始终加双引号、双引号转义；对以 = + - @ 或制表符/回车开头的内容前置单引号防公式注入
fn csv_cell(s: &str) -> String {
    let mut v = s.to_string();
    if v.starts_with('=') || v.starts_with('+') || v.starts_with('-') || v.starts_with('@') || v.starts_with('\t') || v.starts_with('\r') {
        v.insert(0, '\'');
    }
    format!("\"{}\"", v.replace('"', "\"\""))
}

/// 审计 CSV 导出（支持与列表相同的全部筛选条件，最近 10 万条，UTF-8 BOM 便于 Excel 打开）
async fn admin_audit_export(State(st): State<AppState>, Query(q): Query<AuditQuery>) -> Response {
    let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
    let mut pv: Vec<SqlValue> = Vec::new();
    let where_sql = audit_where(&q, &mut pv);
    let stamp: String = db
        .query_row("SELECT strftime('%Y%m%d-%H%M%S','now','localtime')", [], |r| r.get(0))
        .unwrap_or_else(|_| "export".into());
    let mut out = String::from("\u{feff}序号,时间,用户,角色,动作,对象,详情,IP,地区\r\n");
    if let Ok(mut stmt) = db.prepare(&format!(
        "SELECT id, strftime('%Y-%m-%d %H:%M:%S', ts, 'unixepoch', 'localtime'), username, role, action, target, detail, ip, region
         FROM audit_logs{where_sql} ORDER BY id DESC LIMIT 100000"
    )) {
        if let Ok(iter) = stmt.query_map(rusqlite::params_from_iter(pv.iter()), |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, String>(6)?,
                r.get::<_, String>(7)?,
                r.get::<_, String>(8)?,
            ))
        }) {
            for row in iter.flatten() {
                out.push_str(&format!(
                    "{},{},{},{},{},{},{},{},{}\r\n",
                    row.0,
                    csv_cell(&row.1),
                    csv_cell(&row.2),
                    csv_cell(&row.3),
                    csv_cell(&row.4),
                    csv_cell(&row.5),
                    csv_cell(&row.6),
                    csv_cell(&row.7),
                    csv_cell(&row.8)
                ));
            }
        }
    }
    drop(db);
    let filename = format!("videohub-audit-{stamp}.csv");
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/csv; charset=utf-8")
        .header(header::CONTENT_DISPOSITION, format!("attachment; filename=\"{filename}\""))
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from(out))
        .unwrap()
}

#[derive(Deserialize)]
struct StatsQuery {
    days: Option<i64>,
    /// 自定义区间（YYYY-MM-DD，本地日期，含端点）；两者都合法时优先生效
    from: Option<String>,
    to: Option<String>,
    /// 仅导出接口使用：daily / videos / users / groups / announcements
    part: Option<String>,
}

/// 校验并解析 YYYY-MM-DD（年份 1900–2200，校验大小月与闰年）
fn valid_ymd(s: &str) -> Option<(i32, i32, i32)> {
    let b = s.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    if !b.iter().enumerate().all(|(i, c)| i == 4 || i == 7 || c.is_ascii_digit()) {
        return None;
    }
    let y: i32 = s[0..4].parse().ok()?;
    let m: i32 = s[5..7].parse().ok()?;
    let d: i32 = s[8..10].parse().ok()?;
    if !(1900..=2200).contains(&y) || !(1..=12).contains(&m) || d < 1 {
        return None;
    }
    let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    let mdays = [31, if leap { 29 } else { 28 }, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    if d > mdays[(m - 1) as usize] {
        return None;
    }
    Some((y, m, d))
}

/// 解析统计区间：返回 (起始日, 结束日, 起始 unix 秒, 结束 unix 秒, 天数, 是否自定义)。
/// from/to 均合法且 from ≤ to、跨度 1–366 天时按自定义区间；否则回退到 days（1–90，默认 7）。
fn stats_range(db: &Connection, q: &StatsQuery) -> (String, String, i64, i64, i64, bool) {
    let now = now_secs();
    if let (Some(f), Some(t)) = (
        q.from.as_deref().map(|s| s.trim()),
        q.to.as_deref().map(|s| s.trim()),
    ) {
        if valid_ymd(f).is_some() && valid_ymd(t).is_some() && f <= t {
            let fts: i64 = db
                .query_row("SELECT CAST(strftime('%s', ?1 || ' 00:00:00', 'utc') AS INTEGER)", params![f], |r| r.get(0))
                .unwrap_or(0);
            let tts: i64 = db
                .query_row("SELECT CAST(strftime('%s', ?1 || ' 23:59:59', 'utc') AS INTEGER)", params![t], |r| r.get(0))
                .unwrap_or(0);
            let span: i64 = db
                .query_row("SELECT CAST(julianday(?2) - julianday(?1) AS INTEGER) + 1", params![f, t], |r| r.get(0))
                .unwrap_or(0);
            if span >= 1 && span <= 366 && tts > fts {
                return (f.to_string(), t.to_string(), fts, tts, span, true);
            }
        }
    }
    let days = q.days.unwrap_or(7).clamp(1, 90);
    let since = now - (days - 1) * 86400;
    let day_expr = "strftime('%Y-%m-%d', ?1, 'unixepoch', 'localtime')";
    let from_day: String = db
        .query_row(&format!("SELECT {day_expr}"), params![since], |r| r.get(0))
        .unwrap_or_default();
    let to_day: String = db
        .query_row(&format!("SELECT {day_expr}"), params![now], |r| r.get(0))
        .unwrap_or_default();
    (from_day, to_day, since, now, days, false)
}

/// 运营统计核心：播放次数 / 观看时长 / 完播率 / 活跃用户 / 趋势 / 热门视频 / 活跃用户 / 分组分布 / 公告已读 / 异常提醒
fn stats_core(
    db: &Connection,
    from_day: &str,
    to_day: &str,
    from_ts: i64,
    to_ts: i64,
    days: i64,
    custom: bool,
) -> Value {
    use std::collections::HashMap;
    let now = now_secs();
    let plays: i64 = db
        .query_row("SELECT COUNT(*) FROM play_events WHERE ts >= ?1 AND ts <= ?2", params![from_ts, to_ts], |r| r.get(0))
        .unwrap_or(0);
    let active_users: i64 = db
        .query_row(
            "SELECT COUNT(DISTINCT username) FROM play_events WHERE ts >= ?1 AND ts <= ?2",
            params![from_ts, to_ts],
            |r| r.get(0),
        )
        .unwrap_or(0);
    let videos_watched: i64 = db
        .query_row(
            "SELECT COUNT(DISTINCT video_id) FROM play_events WHERE ts >= ?1 AND ts <= ?2",
            params![from_ts, to_ts],
            |r| r.get(0),
        )
        .unwrap_or(0);
    let watch_seconds: f64 = db
        .query_row(
            "SELECT COALESCE(SUM(MIN(max_pos, COALESCE(duration, max_pos))), 0) FROM watch_stats WHERE day >= ?1 AND day <= ?2",
            params![from_day, to_day],
            |r| r.get(0),
        )
        .unwrap_or(0.0);
    let watched_rows: i64 = db
        .query_row("SELECT COUNT(*) FROM watch_stats WHERE day >= ?1 AND day <= ?2 AND max_pos > 0", params![from_day, to_day], |r| r.get(0))
        .unwrap_or(0);
    let completed_rows: i64 = db
        .query_row("SELECT COUNT(*) FROM watch_stats WHERE day >= ?1 AND day <= ?2 AND completed = 1", params![from_day, to_day], |r| r.get(0))
        .unwrap_or(0);
    let completion_rate = if watched_rows > 0 {
        completed_rows as f64 / watched_rows as f64
    } else {
        0.0
    };

    // 按日趋势：播放次数与活跃用户（play_events）+ 观看时长与完播（watch_stats）
    let mut day_plays: HashMap<String, (i64, i64)> = HashMap::new();
    if let Ok(mut stmt) = db.prepare(
        "SELECT strftime('%Y-%m-%d', ts, 'unixepoch', 'localtime') d, COUNT(*), COUNT(DISTINCT username)
         FROM play_events WHERE ts >= ?1 AND ts <= ?2 GROUP BY d",
    ) {
        if let Ok(iter) = stmt.query_map(params![from_ts, to_ts], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?))
        }) {
            for (d, p, u) in iter.flatten() {
                day_plays.insert(d, (p, u));
            }
        }
    }
    let mut day_watch: HashMap<String, (f64, i64)> = HashMap::new();
    if let Ok(mut stmt) = db.prepare(
        "SELECT day, COALESCE(SUM(MIN(max_pos, COALESCE(duration, max_pos))), 0), COALESCE(SUM(completed), 0)
         FROM watch_stats WHERE day >= ?1 AND day <= ?2 GROUP BY day",
    ) {
        if let Ok(iter) = stmt.query_map(params![from_day, to_day], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)?, r.get::<_, i64>(2)?))
        }) {
            for (d, secs, comp) in iter.flatten() {
                day_watch.insert(d, (secs, comp));
            }
        }
    }
    let mut daily: Vec<Value> = Vec::new();
    for i in 0..days {
        let d: String = db
            .query_row(
                "SELECT date(?1, ?2)",
                params![from_day, format!("+{i} days")],
                |r| r.get(0),
            )
            .unwrap_or_default();
        let (pl, us) = day_plays.get(&d).copied().unwrap_or((0, 0));
        let (secs, comp) = day_watch.get(&d).copied().unwrap_or((0.0, 0));
        daily.push(json!({
            "date": d, "plays": pl, "users": us, "watch_seconds": secs, "completed": comp
        }));
    }

    // 各视频观看汇总
    let mut vwatch: HashMap<String, (f64, i64, i64)> = HashMap::new();
    if let Ok(mut stmt) = db.prepare(
        "SELECT video_id, COALESCE(SUM(MIN(max_pos, COALESCE(duration, max_pos))), 0),
                SUM(CASE WHEN max_pos > 0 THEN 1 ELSE 0 END), COALESCE(SUM(completed), 0)
         FROM watch_stats WHERE day >= ?1 AND day <= ?2 GROUP BY video_id",
    ) {
        if let Ok(iter) = stmt.query_map(params![from_day, to_day], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)?, r.get::<_, i64>(2)?, r.get::<_, i64>(3)?))
        }) {
            for (vid, secs, watched, comp) in iter.flatten() {
                vwatch.insert(vid, (secs, watched, comp));
            }
        }
    }
    let mut top_videos: Vec<Value> = Vec::new();
    if let Ok(mut stmt) = db.prepare(
        "SELECT p.video_id, COALESCE(v.title, MAX(NULLIF(p.title, '')), v.rel, '（已删除的视频）'),
                COUNT(*), COUNT(DISTINCT p.username)
         FROM play_events p LEFT JOIN videos v ON v.id = p.video_id
         WHERE p.ts >= ?1 AND p.ts <= ?2 GROUP BY p.video_id ORDER BY COUNT(*) DESC, p.video_id LIMIT 10",
    ) {
        if let Ok(iter) = stmt.query_map(params![from_ts, to_ts], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, i64>(3)?))
        }) {
            for (vid, title, pl, us) in iter.flatten() {
                let (secs, watched, comp) = vwatch.get(&vid).copied().unwrap_or((0.0, 0, 0));
                top_videos.push(json!({
                    "video_id": vid, "title": title, "plays": pl, "users": us,
                    "watch_seconds": secs, "completed": comp,
                    "completion_rate": if watched > 0 { comp as f64 / watched as f64 } else { 0.0 }
                }));
            }
        }
    }

    // 各用户观看汇总
    let mut uwatch: HashMap<String, (f64, i64)> = HashMap::new();
    if let Ok(mut stmt) = db.prepare(
        "SELECT username, COALESCE(SUM(MIN(max_pos, COALESCE(duration, max_pos))), 0), COALESCE(SUM(completed), 0)
         FROM watch_stats WHERE day >= ?1 AND day <= ?2 GROUP BY username",
    ) {
        if let Ok(iter) = stmt.query_map(params![from_day, to_day], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)?, r.get::<_, i64>(2)?))
        }) {
            for (u, secs, comp) in iter.flatten() {
                uwatch.insert(u, (secs, comp));
            }
        }
    }
    let mut top_users: Vec<Value> = Vec::new();
    if let Ok(mut stmt) = db.prepare(
        "SELECT username, COALESCE(MAX(role), ''), COUNT(*), MAX(ts)
         FROM play_events WHERE ts >= ?1 AND ts <= ?2 GROUP BY username ORDER BY COUNT(*) DESC, username LIMIT 10",
    ) {
        if let Ok(iter) = stmt.query_map(params![from_ts, to_ts], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, i64>(3)?))
        }) {
            for (u, role, pl, last_at) in iter.flatten() {
                let (secs, comp) = uwatch.get(&u).copied().unwrap_or((0.0, 0));
                top_users.push(json!({
                    "username": u, "role": role, "plays": pl, "last_at": last_at,
                    "watch_seconds": secs, "completed": comp
                }));
            }
        }
    }

    // 分组播放分布
    let mut groups: Vec<Value> = Vec::new();
    if let Ok(mut stmt) = db.prepare(
        "SELECT p.group_id, COALESCE(NULLIF(g.name, ''), CASE WHEN p.group_id IS NULL THEN '未分组' ELSE '已删除分组' END), COUNT(*)
         FROM play_events p LEFT JOIN groups g ON g.id = p.group_id
         WHERE p.ts >= ?1 AND p.ts <= ?2 GROUP BY p.group_id ORDER BY COUNT(*) DESC",
    ) {
        if let Ok(iter) = stmt.query_map(params![from_ts, to_ts], |r| {
            Ok((r.get::<_, Option<i64>>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?))
        }) {
            for (gid, name, pl) in iter.flatten() {
                groups.push(json!({"group_id": gid, "name": name, "plays": pl}));
            }
        }
    }

    // 公告已读统计（已读按现存用户统计，用户总数取 users 表）
    let total_users: i64 = db.query_row("SELECT COUNT(*) FROM users", [], |r| r.get(0)).unwrap_or(0);
    let mut anns: Vec<Value> = Vec::new();
    if let Ok(mut stmt) = db.prepare(
        "SELECT a.id, a.title, a.created_at,
                (SELECT COUNT(*) FROM announcement_reads r JOIN users u ON u.id = r.user_id WHERE r.announcement_id = a.id)
         FROM announcements a ORDER BY a.id DESC LIMIT 50",
    ) {
        if let Ok(iter) = stmt.query_map([], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, i64>(3)?))
        }) {
            for (id, title, created_at, reads) in iter.flatten() {
                let reads = reads.min(total_users);
                anns.push(json!({
                    "id": id, "title": title, "created_at": created_at,
                    "read_count": reads, "total_users": total_users,
                    "unread_count": (total_users - reads).max(0)
                }));
            }
        }
    }

    // 异常提醒（近 24 小时，独立于所选统计区间，与推送共用 compute_warnings）
    let warnings: Vec<Value> = compute_warnings(db)
        .into_iter()
        .map(|w| json!({"level": w.level, "action": w.action, "count": w.count, "text": w.text}))
        .collect();

    json!({
        "days": days,
        "custom": custom,
        "generated_at": now,
        "range": {"from": from_day, "to": to_day},
        "totals": {
            "plays": plays,
            "watch_seconds": watch_seconds,
            "completed": completed_rows,
            "completion_rate": completion_rate,
            "active_users": active_users,
            "videos": videos_watched
        },
        "daily": daily,
        "top_videos": top_videos,
        "top_users": top_users,
        "groups": groups,
        "announcements": anns,
        "warnings": warnings
    })
}

async fn admin_stats(State(st): State<AppState>, Query(q): Query<StatsQuery>) -> Json<Value> {
    let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
    let (from_day, to_day, from_ts, to_ts, days, custom) = stats_range(&db, &q);
    Json(stats_core(&db, &from_day, &to_day, from_ts, to_ts, days, custom))
}

/// 运营统计 CSV 导出：part=daily（每日趋势，默认）/ videos / users / groups / announcements，筛选参数与 stats 相同
async fn admin_stats_export(State(st): State<AppState>, Query(q): Query<StatsQuery>) -> Response {
    let part: String = q.part.as_deref().unwrap_or("daily").trim().to_lowercase();
    if !matches!(part.as_str(), "daily" | "videos" | "users" | "groups" | "announcements") {
        return err_json(StatusCode::BAD_REQUEST, "不支持的导出内容（part 可选 daily / videos / users / groups / announcements）");
    }
    let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
    let (from_day, to_day, from_ts, to_ts, days, custom) = stats_range(&db, &q);
    let v = stats_core(&db, &from_day, &to_day, from_ts, to_ts, days, custom);
    let local_ts = |ts: i64| -> String {
        db.query_row("SELECT strftime('%Y-%m-%d %H:%M:%S', ?1, 'unixepoch', 'localtime')", params![ts], |r| r.get(0))
            .unwrap_or_default()
    };
    let mut out: String;
    match part.as_str() {
        "videos" => {
            out = String::from("\u{feff}排名,视频ID,标题,播放次数,观看人数,观看时长(秒),完播次数,完播率\r\n");
            for (i, it) in v["top_videos"].as_array().cloned().unwrap_or_default().iter().enumerate() {
                out.push_str(&format!(
                    "{},{},{},{},{},{:.1},{},{:.1}%\r\n",
                    i + 1,
                    csv_cell(it["video_id"].as_str().unwrap_or("")),
                    csv_cell(it["title"].as_str().unwrap_or("")),
                    it["plays"].as_i64().unwrap_or(0),
                    it["users"].as_i64().unwrap_or(0),
                    it["watch_seconds"].as_f64().unwrap_or(0.0),
                    it["completed"].as_i64().unwrap_or(0),
                    it["completion_rate"].as_f64().unwrap_or(0.0) * 100.0
                ));
            }
        }
        "users" => {
            out = String::from("\u{feff}排名,用户,角色,播放次数,观看时长(秒),完播次数,最近播放时间\r\n");
            for (i, it) in v["top_users"].as_array().cloned().unwrap_or_default().iter().enumerate() {
                out.push_str(&format!(
                    "{},{},{},{},{:.1},{},{}\r\n",
                    i + 1,
                    csv_cell(it["username"].as_str().unwrap_or("")),
                    csv_cell(if it["role"].as_str() == Some("admin") { "管理员" } else { "用户" }),
                    it["plays"].as_i64().unwrap_or(0),
                    it["watch_seconds"].as_f64().unwrap_or(0.0),
                    it["completed"].as_i64().unwrap_or(0),
                    csv_cell(&local_ts(it["last_at"].as_i64().unwrap_or(0)))
                ));
            }
        }
        "groups" => {
            let gs = v["groups"].as_array().cloned().unwrap_or_default();
            let sum: i64 = gs.iter().map(|g| g["plays"].as_i64().unwrap_or(0)).sum();
            out = String::from("\u{feff}分组ID,分组,播放次数,占比\r\n");
            for g in gs {
                let pl = g["plays"].as_i64().unwrap_or(0);
                let pct = if sum > 0 { pl as f64 / sum as f64 * 100.0 } else { 0.0 };
                out.push_str(&format!(
                    "{},{},{},{:.1}%\r\n",
                    g["group_id"].as_i64().map(|x| x.to_string()).unwrap_or_default(),
                    csv_cell(g["name"].as_str().unwrap_or("")),
                    pl,
                    pct
                ));
            }
        }
        "announcements" => {
            out = String::from("\u{feff}公告ID,标题,发布时间,已读人数,用户总数,未读人数,已读率\r\n");
            for a in v["announcements"].as_array().cloned().unwrap_or_default() {
                let total = a["total_users"].as_i64().unwrap_or(0);
                let reads = a["read_count"].as_i64().unwrap_or(0);
                let pct = if total > 0 { reads as f64 / total as f64 * 100.0 } else { 0.0 };
                out.push_str(&format!(
                    "{},{},{},{},{},{},{:.1}%\r\n",
                    a["id"].as_i64().unwrap_or(0),
                    csv_cell(a["title"].as_str().unwrap_or("")),
                    csv_cell(&local_ts(a["created_at"].as_i64().unwrap_or(0))),
                    reads,
                    total,
                    a["unread_count"].as_i64().unwrap_or(0),
                    pct
                ));
            }
        }
        _ => {
            out = format!(
                "\u{feff}统计区间,{},至{},（{}天）\r\n日期,播放次数,活跃用户,观看时长(秒),完播记录数\r\n",
                from_day, to_day, days
            );
            for d in v["daily"].as_array().cloned().unwrap_or_default() {
                out.push_str(&format!(
                    "{},{},{},{:.1},{}\r\n",
                    csv_cell(d["date"].as_str().unwrap_or("")),
                    d["plays"].as_i64().unwrap_or(0),
                    d["users"].as_i64().unwrap_or(0),
                    d["watch_seconds"].as_f64().unwrap_or(0.0),
                    d["completed"].as_i64().unwrap_or(0)
                ));
            }
        }
    }
    let stamp: String = db
        .query_row("SELECT strftime('%Y%m%d-%H%M%S','now','localtime')", [], |r| r.get(0))
        .unwrap_or_else(|_| "export".into());
    drop(db);
    let filename = format!("videohub-stats-{part}-{stamp}.csv");
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/csv; charset=utf-8")
        .header(header::CONTENT_DISPOSITION, format!("attachment; filename=\"{filename}\""))
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from(out))
        .unwrap()
}

#[derive(Deserialize)]
struct LoginBody {
    password: String,
    #[serde(default)]
    captcha_id: Option<String>,
    #[serde(default)]
    captcha_code: Option<String>,
    /// 管理员开启 TOTP 二次验证后必填：6 位动态码
    #[serde(default)]
    otp: Option<String>,
}

// ───────────────────────────── 登录图形验证码（防爆破 / 防机器人） ─────────────────────────────

#[derive(Clone)]
struct CaptchaEntry {
    code: String,
    expires: i64,
}

struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 33
    }
    fn range(&mut self, n: u64) -> u64 {
        if n == 0 {
            0
        } else {
            self.next() % n
        }
    }
}

fn captcha_digit_rows(d: u8) -> [&'static str; 7] {
    match d {
        0 => ["01110", "10001", "10001", "10001", "10001", "10001", "01110"],
        1 => ["00100", "01100", "00100", "00100", "00100", "00100", "01110"],
        2 => ["01110", "10001", "00001", "00010", "00100", "01000", "11111"],
        3 => ["11111", "00010", "00100", "00010", "00001", "10001", "01110"],
        4 => ["00010", "00110", "01010", "10010", "11111", "00010", "00010"],
        5 => ["11111", "10000", "11110", "00001", "00001", "10001", "01110"],
        6 => ["00110", "01000", "10000", "11110", "10001", "10001", "01110"],
        7 => ["11111", "00001", "00010", "00100", "01000", "01000", "01000"],
        8 => ["01110", "10001", "10001", "01110", "10001", "10001", "01110"],
        _ => ["01110", "10001", "10001", "01111", "00001", "00010", "01100"],
    }
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            let mask = if crc & 1 != 0 { 0xEDB8_8320 } else { 0 };
            crc = (crc >> 1) ^ mask;
        }
    }
    !crc
}

fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for &x in data {
        a = (a + x as u32) % 65521;
        b = (b + a) % 65521;
    }
    (b << 16) | a
}

fn png_chunk(out: &mut Vec<u8>, typ: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(typ);
    out.extend_from_slice(data);
    let mut crc_in = Vec::with_capacity(4 + data.len());
    crc_in.extend_from_slice(typ);
    crc_in.extend_from_slice(data);
    out.extend_from_slice(&crc32(&crc_in).to_be_bytes());
}

fn b64_encode(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity((data.len() + 2) / 3 * 4);
    let mut i = 0usize;
    while i + 3 <= data.len() {
        let n = ((data[i] as u32) << 16) | ((data[i + 1] as u32) << 8) | data[i + 2] as u32;
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(T[(n >> 6) as usize & 63] as char);
        out.push(T[n as usize & 63] as char);
        i += 3;
    }
    let rem = data.len() - i;
    if rem == 1 {
        let n = (data[i] as u32) << 16;
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push('=');
        out.push('=');
    } else if rem == 2 {
        let n = ((data[i] as u32) << 16) | ((data[i + 1] as u32) << 8);
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(T[(n >> 6) as usize & 63] as char);
        out.push('=');
    }
    out
}

/// 把 RGB 像素编码为未压缩 PNG（无第三方依赖，浏览器可直接显示）
fn encode_png_rgb(w: u32, h: u32, rgb: &[u8]) -> Vec<u8> {
    let row_len = w as usize * 3;
    let mut raw = Vec::with_capacity((row_len + 1) * h as usize);
    for y in 0..h as usize {
        raw.push(0u8);
        raw.extend_from_slice(&rgb[y * row_len..(y + 1) * row_len]);
    }
    let mut z: Vec<u8> = vec![0x78, 0x01];
    let mut i = 0usize;
    while i < raw.len() {
        let n = (raw.len() - i).min(65535);
        let last = i + n >= raw.len();
        z.push(if last { 0x01 } else { 0x00 });
        z.extend_from_slice(&(n as u16).to_le_bytes());
        z.extend_from_slice(&(!(n as u16)).to_le_bytes());
        z.extend_from_slice(&raw[i..i + n]);
        i += n;
    }
    z.extend_from_slice(&adler32(&raw).to_be_bytes());
    let mut out: Vec<u8> = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&w.to_be_bytes());
    ihdr.extend_from_slice(&h.to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
    png_chunk(&mut out, b"IHDR", &ihdr);
    png_chunk(&mut out, b"IDAT", &z);
    png_chunk(&mut out, b"IEND", &[]);
    out
}

const CAP_W: usize = 136;
const CAP_H: usize = 44;
const CAP_SCALE: usize = 4;

/// 生成 4 位数字验证码图片：随机颜色字符 + 上下/水平抖动 + 浅灰干扰线/噪点（字符为实心方格，浅灰噪声不影响辨识）
fn render_captcha_png(code: &str) -> Vec<u8> {
    let mut seed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(1);
    seed ^= (code.as_ptr() as usize as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    let mut rng = Lcg(seed);
    let mut buf = vec![0u8; CAP_W * CAP_H * 3];
    for px in buf.chunks_mut(3) {
        let v = 246 + rng.range(8) as u8;
        px[0] = v;
        px[1] = v;
        px[2] = v;
    }
    let mut set_px = |x: i32, y: i32, c: [u8; 3]| {
        if x >= 0 && y >= 0 && (x as usize) < CAP_W && (y as usize) < CAP_H {
            let i = (y as usize * CAP_W + x as usize) * 3;
            buf[i] = c[0];
            buf[i + 1] = c[1];
            buf[i + 2] = c[2];
        }
    };
    // 浅灰干扰线（先画，字符覆盖其上）
    for _ in 0..5 {
        let x0 = rng.range(CAP_W as u64) as i32;
        let y0 = rng.range(CAP_H as u64) as i32;
        let x1 = rng.range(CAP_W as u64) as i32;
        let y1 = rng.range(CAP_H as u64) as i32;
        let g = 170 + rng.range(40) as u8;
        let steps = (x1 - x0).abs().max((y1 - y0).abs()).max(1);
        for s in 0..=steps {
            let t = s as f64 / steps as f64;
            let x = x0 + ((x1 - x0) as f64 * t) as i32;
            let y = y0 + ((y1 - y0) as f64 * t) as i32;
            set_px(x, y, [g, g, g]);
            if s % 3 == 0 {
                set_px(x, y + 1, [g.saturating_add(2), g.saturating_add(2), g.saturating_add(2)]);
            }
        }
    }
    // 浅灰噪点
    for _ in 0..70 {
        let x = rng.range(CAP_W as u64) as i32;
        let y = rng.range(CAP_H as u64) as i32;
        let g = 165 + rng.range(45) as u8;
        set_px(x, y, [g, g, g]);
    }
    // 字符
    let palette: [[u8; 3]; 6] = [
        [30, 60, 140],
        [20, 105, 60],
        [135, 30, 40],
        [90, 40, 130],
        [25, 90, 110],
        [140, 70, 20],
    ];
    let mut x = 6i32;
    for ch in code.chars() {
        let d = if ch.is_ascii_digit() {
            (ch as u8) - b'0'
        } else {
            0
        };
        let rows = captcha_digit_rows(d);
        let y0 = 6 + rng.range(7) as i32;
        let base = palette[rng.range(palette.len() as u64) as usize];
        let col = [
            (base[0] as i32 + rng.range(21) as i32 - 10).clamp(0, 255) as u8,
            (base[1] as i32 + rng.range(21) as i32 - 10).clamp(0, 255) as u8,
            (base[2] as i32 + rng.range(21) as i32 - 10).clamp(0, 255) as u8,
        ];
        for (r, row) in rows.iter().enumerate() {
            for (c, b) in row.bytes().enumerate() {
                if b == b'1' {
                    for dy in 0..CAP_SCALE as i32 {
                        for dx in 0..CAP_SCALE as i32 {
                            set_px(
                                x + c as i32 * CAP_SCALE as i32 + dx,
                                y0 + r as i32 * CAP_SCALE as i32 + dy,
                                col,
                            );
                        }
                    }
                }
            }
        }
        x += (CAP_SCALE as i32) * 5 + 7 + rng.range(8) as i32;
    }
    encode_png_rgb(CAP_W as u32, CAP_H as u32, &buf)
}

async fn api_captcha(State(st): State<AppState>) -> Response {
    let tok = random_token();
    let hex: Vec<u8> = tok.bytes().filter(|b| b.is_ascii_hexdigit()).collect();
    let mut code = String::new();
    for i in 0..4usize {
        let hi = hex
            .get(i * 2)
            .map(|b| (*b as char).to_digit(16).unwrap_or(0))
            .unwrap_or(0);
        let lo = hex
            .get(i * 2 + 1)
            .map(|b| (*b as char).to_digit(16).unwrap_or(0))
            .unwrap_or(0);
        let d = ((hi * 16 + lo) % 10) as u32;
        code.push(std::char::from_digit(d, 10).unwrap_or('0'));
    }
    let id: String = tok.chars().take(16).collect();
    let png = render_captcha_png(&code);
    let img = format!("data:image/png;base64,{}", b64_encode(&png));
    let now = now_secs();
    {
        let mut m = st.captchas.lock().unwrap_or_else(|p| p.into_inner());
        m.retain(|_, e| e.expires > now);
        m.insert(
            id.clone(),
            CaptchaEntry {
                code,
                expires: now + 180,
            },
        );
    }
    (
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({ "id": id, "image": img, "expires_in": 180 })),
    )
        .into_response()
}

// 校验并一次性消费验证码（无论对错都作废，需重新获取）
fn captcha_verify(st: &AppState, id: Option<&str>, code: Option<&str>) -> Result<(), String> {
    let id = id.unwrap_or("").trim().to_string();
    let code = code.unwrap_or("").trim().to_ascii_uppercase();
    if id.is_empty() || code.is_empty() {
        return Err("请输入图形验证码".into());
    }
    let entry = {
        let mut m = st.captchas.lock().unwrap_or_else(|p| p.into_inner());
        m.remove(&id)
    };
    match entry {
        Some(e) if e.expires >= now_secs() && e.code.eq_ignore_ascii_case(&code) => Ok(()),
        Some(_) => Err("验证码错误或已过期，请刷新验证码后重试".into()),
        None => Err("验证码已失效，请刷新验证码后重试".into()),
    }
}

// ───────────────────────────── 登录限速（防暴力破解） ─────────────────────────────

#[derive(Default, Clone)]
struct LoginGuard {
    fails: Vec<i64>,
    locked_until: i64,
}

fn lg_keys_admin(ip: &str) -> Vec<(String, usize)> {
    vec![(format!("admin|{ip}"), 5), (format!("ip|{ip}"), 20)]
}

fn lg_keys_user(ip: &str, username: &str) -> Vec<(String, usize)> {
    vec![(format!("user|{ip}|{username}"), 5), (format!("ip|{ip}"), 20)]
}

fn lg_blocked(st: &AppState, keys: &[(String, usize)]) -> Option<i64> {
    let now = now_secs();
    let g = st.login_guard.lock().unwrap_or_else(|p| p.into_inner());
    let mut rem = 0i64;
    for (k, _) in keys {
        if let Some(e) = g.get(k) {
            if e.locked_until > now {
                rem = rem.max(e.locked_until - now);
            }
        }
    }
    if rem > 0 {
        Some(rem)
    } else {
        None
    }
}

/// 记录一次失败；达到阈值后锁定（阈值 5 → 60s 起步每多一次 ×2，封顶 900s；阈值 20 的 IP 级 300s 起步），返回最新剩余锁定秒数（未触发则 0）
fn lg_fail(st: &AppState, keys: &[(String, usize)]) -> i64 {
    let now = now_secs();
    let mut g = st.login_guard.lock().unwrap_or_else(|p| p.into_inner());
    if g.len() > 5000 {
        g.retain(|_, v| !v.fails.is_empty() || v.locked_until > now);
    }
    let mut max_lock = 0i64;
    for (k, th) in keys {
        let e = g.entry(k.clone()).or_default();
        e.fails.retain(|t| now - *t < 900);
        e.fails.push(now);
        if e.fails.len() >= *th {
            let over = (e.fails.len() - *th).min(6) as u32;
            let base: i64 = if *th <= 6 { 60 } else { 300 };
            let dur = base.saturating_mul(1i64 << over).min(900);
            let until = now + dur;
            if until > e.locked_until {
                e.locked_until = until;
            }
            max_lock = max_lock.max(e.locked_until - now);
        }
    }
    max_lock
}

fn lg_clear(st: &AppState, keys: &[(String, usize)]) {
    let mut g = st.login_guard.lock().unwrap_or_else(|p| p.into_inner());
    for (k, _) in keys {
        g.remove(k);
    }
}

fn err_429(secs: i64) -> Response {
    let mut r = err_json(
        StatusCode::TOO_MANY_REQUESTS,
        &format!("登录失败次数过多，请 {} 秒后再试", secs.max(1)),
    );
    if let Ok(v) = header::HeaderValue::from_str(&secs.max(1).to_string()) {
        r.headers_mut().insert(header::RETRY_AFTER, v);
    }
    r
}

async fn admin_login(
    State(st): State<AppState>,
    Extension(ci): Extension<ClientIp>,
    https: Option<Extension<HttpsFlag>>,
    Json(b): Json<LoginBody>,
) -> Response {
    let secure = https.is_some();
    let keys = lg_keys_admin(&ci.0);
    if let Some(rem) = lg_blocked(&st, &keys) {
        return err_429(rem);
    }
    if let Err(e) = captcha_verify(&st, b.captcha_id.as_deref(), b.captcha_code.as_deref()) {
        return err_json(StatusCode::BAD_REQUEST, &e);
    }
    let pass = match &st.admin_pass {
        Some(p) => p.clone(),
        None => {
            audit_log(&st, &ci.0, "admin", "admin", "登录失败", "", "后台管理未启用");
            return err_json(StatusCode::FORBIDDEN, "后台管理未启用：启动参数需提供 --admin-pass");
        }
    };
    if !ct_eq(b.password.trim(), &pass) {
        let lock = lg_fail(&st, &keys);
        audit_log(&st, &ci.0, "admin", "admin", "登录失败", "", "管理密码错误");
        if lock > 0 {
            audit_log(&st, &ci.0, "admin", "admin", "登录锁定", "", &format!("失败次数过多，锁定 {lock} 秒"));
            return err_429(lock);
        }
        return err_json(StatusCode::UNAUTHORIZED, "密码错误");
    }
    // 管理员 TOTP 二次验证（已启用时必填；同一 30 秒窗口的动态码用过即失效）
    let (otp_enabled, otp_secret, otp_last) = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        admin_2fa_state(&db)
    };
    if otp_enabled && !otp_secret.is_empty() {
        let code = b.otp.clone().unwrap_or_default();
        match totp_match_step(&otp_secret, &code).filter(|s| *s > otp_last) {
            Some(step) => {
                let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
                let _ = setting_set(&db, "admin_totp_last_step", &step.to_string());
            }
            None => {
                let lock = lg_fail(&st, &keys);
                let detail = if code.trim().is_empty() {
                    "缺少二次验证码"
                } else {
                    "二次验证码错误或已使用"
                };
                audit_log(&st, &ci.0, "admin", "admin", "登录失败", "", detail);
                if lock > 0 {
                    audit_log(&st, &ci.0, "admin", "admin", "登录锁定", "", &format!("失败次数过多，锁定 {lock} 秒"));
                    return err_429(lock);
                }
                return err_json(
                    StatusCode::UNAUTHORIZED,
                    if code.trim().is_empty() { "需要二次验证码（6 位动态码）" } else { "二次验证码错误或已失效" },
                );
            }
        }
    }
    lg_clear(&st, &keys);
    let token = random_token();
    let now = now_secs();
    {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let _ = db.execute(
            "DELETE FROM sessions WHERE created_at < ?1",
            params![now - 30 * 86400],
        );
        let _ = db.execute(
            "INSERT INTO sessions(token, role, user_id, created_at) VALUES(?1, 'admin', NULL, ?2)",
            params![token, now],
        );
    }
    audit_log(&st, &ci.0, "admin", "admin", "登录", "", "管理员登录成功");
    add_set_cookie(
        Json(json!({ "token": token, "role": "admin", "username": "admin" })).into_response(),
        &session_cookie(&token, secure),
    )
}

async fn api_logout(
    State(st): State<AppState>,
    Extension(actor): Extension<Actor>,
    Extension(ci): Extension<ClientIp>,
    https: Option<Extension<HttpsFlag>>,
    headers: HeaderMap,
) -> Response {
    let secure = https.is_some();
    let (uname, role) = actor_name_role(&actor);
    if let Some(t) = request_token(&headers) {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let _ = db.execute("DELETE FROM sessions WHERE token=?1", params![t]);
    }
    audit_log(&st, &ci.0, &uname, role, "退出登录", "", "");
    add_set_cookie(Json(json!({ "ok": true })).into_response(), &clear_cookie(secure))
}

// ───────────────────────────── 用户管理 ─────────────────────────────

fn hash_password(pw: &str) -> Option<String> {
    let salt = SaltString::generate(&mut OsRng);
    Argon2::default()
        .hash_password(pw.as_bytes(), &salt)
        .ok()
        .map(|h| h.to_string())
}

fn verify_password(pw: &str, hash: &str) -> bool {
    match PasswordHash::new(hash) {
        Ok(parsed) => Argon2::default()
            .verify_password(pw.as_bytes(), &parsed)
            .is_ok(),
        Err(_) => false,
    }
}

// 用户名不存在时也对固定 dummy hash 跑一次 argon2 校验，抹平耗时差异，避免通过登录耗时枚举用户名
static DUMMY_PASSWORD_HASH: std::sync::OnceLock<String> = std::sync::OnceLock::new();
fn dummy_password_hash() -> &'static str {
    DUMMY_PASSWORD_HASH.get_or_init(|| {
        hash_password("videohub-dummy-password-for-timing-only").unwrap_or_default()
    })
}

fn clean_username(raw: &str) -> Result<String, String> {
    let name = raw.trim();
    if name.is_empty() || name.chars().count() > 32 {
        return Err("用户名需为 1–32 个字符".into());
    }
    if name.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("用户名不能包含空白或控制字符".into());
    }
    Ok(name.to_string())
}

// ───────────── 密码策略（按用户配置：长度 / 字符要求 / 有效期） ─────────────

#[derive(Clone, Copy)]
struct PasswordPolicy {
    min_length: i64,
    require_upper: bool,
    require_lower: bool,
    require_digit: bool,
    require_symbol: bool,
    expire_days: i64,
}

impl Default for PasswordPolicy {
    fn default() -> Self {
        PasswordPolicy {
            min_length: 8,
            require_upper: false,
            require_lower: false,
            require_digit: true,
            require_symbol: false,
            expire_days: 0,
        }
    }
}

fn policy_of(db: &Connection, uid: i64) -> PasswordPolicy {
    db.query_row(
        "SELECT min_length, require_upper, require_lower, require_digit, require_symbol, expire_days
         FROM password_policies WHERE user_id=?1",
        params![uid],
        |r| {
            Ok(PasswordPolicy {
                min_length: r.get(0)?,
                require_upper: r.get::<_, i64>(1)? != 0,
                require_lower: r.get::<_, i64>(2)? != 0,
                require_digit: r.get::<_, i64>(3)? != 0,
                require_symbol: r.get::<_, i64>(4)? != 0,
                expire_days: r.get(5)?,
            })
        },
    )
    .unwrap_or_default()
}

fn policy_json(p: &PasswordPolicy) -> Value {
    json!({
        "min_length": p.min_length,
        "require_upper": p.require_upper,
        "require_lower": p.require_lower,
        "require_digit": p.require_digit,
        "require_symbol": p.require_symbol,
        "expire_days": p.expire_days,
    })
}

fn policy_text(p: &PasswordPolicy) -> String {
    let mut s = format!("最小 {} 位", p.min_length);
    let mut req = Vec::new();
    if p.require_upper {
        req.push("大写字母");
    }
    if p.require_lower {
        req.push("小写字母");
    }
    if p.require_digit {
        req.push("数字");
    }
    if p.require_symbol {
        req.push("符号");
    }
    if !req.is_empty() {
        s.push_str(&format!("，需包含{}", req.join("/")));
    }
    if p.expire_days > 0 {
        s.push_str(&format!("，{} 天过期", p.expire_days));
    } else {
        s.push_str("，永不过期");
    }
    s
}

fn validate_password_by_policy(pw: &str, pol: &PasswordPolicy, username: &str) -> Result<(), String> {
    let n = pw.chars().count();
    if n < pol.min_length as usize {
        return Err(format!("密码长度至少 {} 位（当前 {} 位）", pol.min_length, n));
    }
    if n > 128 {
        return Err("密码长度不能超过 128 位".into());
    }
    if !username.is_empty() && pw.eq_ignore_ascii_case(username) {
        return Err("密码不能与用户名相同".into());
    }
    let has_upper = pw.chars().any(|c| c.is_ascii_uppercase());
    let has_lower = pw.chars().any(|c| c.is_ascii_lowercase());
    let has_digit = pw.chars().any(|c| c.is_ascii_digit());
    let has_symbol = pw.chars().any(|c| !c.is_ascii_alphanumeric() && !c.is_whitespace());
    if pol.require_upper && !has_upper {
        return Err("密码需包含大写字母".into());
    }
    if pol.require_lower && !has_lower {
        return Err("密码需包含小写字母".into());
    }
    if pol.require_digit && !has_digit {
        return Err("密码需包含数字".into());
    }
    if pol.require_symbol && !has_symbol {
        return Err("密码需包含符号（如 !@#_- 等非字母数字字符）".into());
    }
    Ok(())
}

fn password_expired(db: &Connection, uid: i64) -> bool {
    let pol = policy_of(db, uid);
    if pol.expire_days <= 0 {
        return false;
    }
    let changed: i64 = db
        .query_row(
            "SELECT COALESCE(pass_changed_at, 0) FROM users WHERE id=?1",
            params![uid],
            |r| r.get(0),
        )
        .unwrap_or(0);
    changed > 0 && now_secs() - changed > pol.expire_days * 86400
}

#[derive(Deserialize)]
struct PolicyBody {
    min_length: i64,
    #[serde(default)]
    require_upper: bool,
    #[serde(default)]
    require_lower: bool,
    #[serde(default)]
    require_digit: bool,
    #[serde(default)]
    require_symbol: bool,
    #[serde(default)]
    expire_days: i64,
}

async fn admin_user_password_policy(
    State(st): State<AppState>,
    Extension(ci): Extension<ClientIp>,
    Path(id): Path<i64>,
    Json(b): Json<PolicyBody>,
) -> Response {
    if !(6..=64).contains(&b.min_length) {
        return err_json(StatusCode::BAD_REQUEST, "最小长度需为 6–64 位");
    }
    if !(0..=3650).contains(&b.expire_days) {
        return err_json(StatusCode::BAD_REQUEST, "有效期天数需为 0–3650（0 表示永不过期）");
    }
    let pol = PasswordPolicy {
        min_length: b.min_length,
        require_upper: b.require_upper,
        require_lower: b.require_lower,
        require_digit: b.require_digit,
        require_symbol: b.require_symbol,
        expire_days: b.expire_days,
    };
    let uname: Option<String> = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let u: Option<String> = db
            .query_row("SELECT username FROM users WHERE id=?1", params![id], |r| r.get(0))
            .ok();
        if u.is_some() {
            let exists: bool = db
                .query_row("SELECT 1 FROM password_policies WHERE user_id=?1", params![id], |_| Ok(true))
                .unwrap_or(false);
            let vals = params![
                id,
                pol.min_length,
                pol.require_upper as i64,
                pol.require_lower as i64,
                pol.require_digit as i64,
                pol.require_symbol as i64,
                pol.expire_days,
                now_secs()
            ];
            if exists {
                let _ = db.execute(
                    "UPDATE password_policies SET min_length=?2, require_upper=?3, require_lower=?4, require_digit=?5, require_symbol=?6, expire_days=?7, updated_at=?8 WHERE user_id=?1",
                    vals,
                );
            } else {
                let _ = db.execute(
                    "INSERT INTO password_policies(user_id, min_length, require_upper, require_lower, require_digit, require_symbol, expire_days, updated_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
                    vals,
                );
            }
        }
        u
    };
    match uname {
        Some(name) => {
            audit_log(
                &st,
                &ci.0,
                "admin",
                "admin",
                "修改密码策略",
                &name,
                &format!("密码策略：{}", policy_text(&pol)),
            );
            Json(json!({ "ok": true, "policy": policy_json(&pol) })).into_response()
        }
        None => err_json(StatusCode::NOT_FOUND, "用户不存在"),
    }
}

#[derive(Deserialize)]
struct MePasswordBody {
    old_password: String,
    new_password: String,
}

// 普通用户自行修改密码（密码过期时仅允许调用本接口与退出登录）
async fn me_password_change(
    State(st): State<AppState>,
    Extension(actor): Extension<Actor>,
    Extension(ci): Extension<ClientIp>,
    headers: HeaderMap,
    Json(b): Json<MePasswordBody>,
) -> Response {
    let (uid, uname) = match &actor {
        Actor::Admin => return err_json(StatusCode::BAD_REQUEST, "管理员密码由服务器环境变量管理，不能在网页修改"),
        Actor::User { id, username } => (*id, username.clone()),
    };
    let hash: Option<String> = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        db.query_row("SELECT pass_hash FROM users WHERE id=?1", params![uid], |r| r.get(0))
            .ok()
    };
    let hash = match hash {
        Some(h) => h,
        None => return err_json(StatusCode::NOT_FOUND, "用户不存在"),
    };
    let oldp = b.old_password.clone();
    let ok = tokio::task::spawn_blocking(move || verify_password(&oldp, &hash))
        .await
        .unwrap_or(false);
    if !ok {
        audit_log(&st, &ci.0, &uname, "user", "修改密码", &uname, "原密码不正确");
        return err_json(StatusCode::BAD_REQUEST, "原密码不正确");
    }
    let pol = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        policy_of(&db, uid)
    };
    if b.new_password == b.old_password {
        return err_json(StatusCode::BAD_REQUEST, "新密码不能与原密码相同");
    }
    if let Err(e) = validate_password_by_policy(&b.new_password, &pol, &uname) {
        return err_json(StatusCode::BAD_REQUEST, &e);
    }
    let np = b.new_password.clone();
    let new_hash = match tokio::task::spawn_blocking(move || hash_password(&np)).await {
        Ok(Some(h)) => h,
        _ => return err_json(StatusCode::INTERNAL_SERVER_ERROR, "密码哈希失败"),
    };
    {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let _ = db.execute(
            "UPDATE users SET pass_hash=?2, pass_changed_at=?3 WHERE id=?1",
            params![uid, new_hash, now_secs()],
        );
        // 其他设备的旧会话失效，保留当前会话
        match request_token(&headers) {
            Some(t) => {
                let _ = db.execute(
                    "DELETE FROM sessions WHERE role='user' AND user_id=?1 AND token<>?2",
                    params![uid, t],
                );
            }
            None => {
                let _ = db.execute(
                    "DELETE FROM sessions WHERE role='user' AND user_id=?1",
                    params![uid],
                );
            }
        }
    }
    audit_log(
        &st,
        &ci.0,
        &uname,
        "user",
        "修改密码",
        &uname,
        &format!("自行修改密码（策略：{}）", policy_text(&pol)),
    );
    Json(json!({ "ok": true })).into_response()
}

#[derive(Deserialize)]
struct UserLoginBody {
    username: String,
    password: String,
    #[serde(default)]
    captcha_id: Option<String>,
    #[serde(default)]
    captcha_code: Option<String>,
}

async fn user_login(
    State(st): State<AppState>,
    Extension(ci): Extension<ClientIp>,
    https: Option<Extension<HttpsFlag>>,
    Json(b): Json<UserLoginBody>,
) -> Response {
    let secure = https.is_some();
    let username = b.username.trim().to_string();
    let keys = lg_keys_user(&ci.0, &username);
    if let Some(rem) = lg_blocked(&st, &keys) {
        return err_429(rem);
    }
    if let Err(e) = captcha_verify(&st, b.captcha_id.as_deref(), b.captcha_code.as_deref()) {
        return err_json(StatusCode::BAD_REQUEST, &e);
    }
    let row: Option<(i64, String, i64)> = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        db.query_row(
            "SELECT id, pass_hash, COALESCE(disabled,0) FROM users WHERE username=?1",
            params![username],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .ok()
    };
    let mut ldap_used = false;
    let (uid, disabled): (i64, i64) = match row {
        Some((uid, hash, disabled)) => {
            let pw = b.password.clone();
            let ok = tokio::task::spawn_blocking(move || verify_password(&pw, &hash))
                .await
                .unwrap_or(false);
            if ok {
                (uid, disabled)
            } else if disabled == 0 && ldap_login_attempt(&st, &username, &b.password).await {
                // 本地密码不匹配时尝试 LDAP 绑定（LDAP 账号实际走目录校验）
                ldap_used = true;
                (uid, 0)
            } else {
                let lock = lg_fail(&st, &keys);
                audit_log(&st, &ci.0, &username, "user", "登录失败", "", "密码错误");
                if lock > 0 {
                    audit_log(&st, &ci.0, &username, "user", "登录锁定", "", &format!("失败次数过多，锁定 {lock} 秒"));
                    return err_429(lock);
                }
                return err_json(StatusCode::UNAUTHORIZED, "用户名或密码错误");
            }
        }
        None => {
            // 均时：对固定 dummy hash 也跑一次 argon2，避免按登录耗时枚举用户名
            let dh = dummy_password_hash().to_string();
            let pw_try = b.password.clone();
            let _ = tokio::task::spawn_blocking(move || verify_password(&pw_try, &dh)).await;
            if ldap_login_attempt(&st, &username, &b.password).await {
                ldap_used = true;
                match ensure_ldap_user(&st, &username) {
                    Ok(id) => (id, 0),
                    Err(e) => return err_json(StatusCode::INTERNAL_SERVER_ERROR, &e),
                }
            } else {
                let lock = lg_fail(&st, &keys);
                audit_log(&st, &ci.0, &username, "", "登录失败", "", "用户名不存在");
                if lock > 0 {
                    audit_log(&st, &ci.0, &username, "", "登录锁定", "", &format!("失败次数过多，锁定 {lock} 秒"));
                    return err_429(lock);
                }
                return err_json(StatusCode::UNAUTHORIZED, "用户名或密码错误");
            }
        }
    };
    if disabled != 0 {
        audit_log(&st, &ci.0, &username, "user", "登录失败", "", "账号已被禁用");
        return err_json(StatusCode::FORBIDDEN, "账号已被禁用，请联系管理员");
    }
    lg_clear(&st, &keys);
    let token = random_token();
    let now = now_secs();
    {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let _ = db.execute(
            "DELETE FROM sessions WHERE created_at < ?1",
            params![now - 30 * 86400],
        );
        let _ = db.execute(
            "INSERT INTO sessions(token, role, user_id, created_at) VALUES(?1, 'user', ?2, ?3)",
            params![token, uid, now],
        );
    }
    audit_log(
        &st,
        &ci.0,
        &username,
        "user",
        "登录",
        "",
        if ldap_used { "LDAP 目录登录成功（本地无账号时自动建号）" } else { "普通用户登录成功" },
    );
    let (expired, pol_json) = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        (password_expired(&db, uid), policy_json(&policy_of(&db, uid)))
    };
    add_set_cookie(
        Json(json!({
            "token": token, "role": "user", "username": username, "user_id": uid,
            "password_expired": expired, "password_policy": pol_json
        }))
        .into_response(),
        &session_cookie(&token, secure),
    )
}

#[derive(Deserialize)]
struct CreateUserBody {
    username: String,
    password: String,
}

async fn admin_users(State(st): State<AppState>) -> Json<Value> {
    let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
    let mut out: Vec<Value> = Vec::new();
    if let Ok(mut stmt) = db.prepare("SELECT id, username, created_at, can_download, COALESCE(disabled,0) FROM users ORDER BY id") {
        if let Ok(iter) = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
            ))
        }) {
            for (id, username, created, can_dl, disabled) in iter.flatten() {
                let mut grants: Vec<Value> = Vec::new();
                if let Ok(mut gs) = db.prepare(
                    "SELECT g.id, g.name, ug.perms FROM user_groups ug JOIN groups g ON g.id = ug.group_id
                     WHERE ug.user_id = ?1 ORDER BY g.id",
                ) {
                    if let Ok(gi) = gs.query_map(params![id], |r| {
                        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?))
                    }) {
                        for (gid, gname, perms) in gi.flatten() {
                            grants.push(json!({ "group_id": gid, "name": gname, "perms": perms }));
                        }
                    }
                }
                let pol = policy_of(&db, id);
                let changed: i64 = db
                    .query_row("SELECT COALESCE(pass_changed_at, 0) FROM users WHERE id=?1", params![id], |r| r.get(0))
                    .unwrap_or(0);
                let expired = pol.expire_days > 0 && changed > 0 && now_secs() - changed > pol.expire_days * 86400;
                out.push(json!({
                    "id": id, "username": username, "created_at": created, "can_download": can_dl != 0,
                    "disabled": disabled != 0,
                    "grants": grants, "policy": policy_json(&pol), "password_expired": expired,
                    "pass_changed_at": changed
                }));
            }
        }
    }
    Json(json!({ "users": out }))
}

async fn admin_user_create(
    State(st): State<AppState>,
    Extension(ci): Extension<ClientIp>,
    Json(b): Json<CreateUserBody>,
) -> Response {
    let username = match clean_username(&b.username) {
        Ok(u) => u,
        Err(e) => return err_json(StatusCode::BAD_REQUEST, &e),
    };
    let default_pol = PasswordPolicy::default();
    let password = match validate_password_by_policy(&b.password, &default_pol, &username) {
        Ok(()) => b.password.clone(),
        Err(e) => {
            return err_json(
                StatusCode::BAD_REQUEST,
                &format!("{e}（新用户默认密码策略：{}）", policy_text(&default_pol)),
            )
        }
    };
    let hash = match tokio::task::spawn_blocking(move || hash_password(&password)).await {
        Ok(Some(h)) => h,
        _ => return err_json(StatusCode::INTERNAL_SERVER_ERROR, "密码哈希失败"),
    };
    let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
    let now = now_secs();
    match db.execute(
        "INSERT INTO users(username, pass_hash, created_at, pass_changed_at) VALUES(?1, ?2, ?3, ?3)",
        params![username, hash, now],
    ) {
        Ok(_) => {
            let id = db.last_insert_rowid();
            audit_log(&st, &ci.0, "admin", "admin", "创建用户", &username, "新建普通用户");
            Json(json!({ "id": id, "username": username })).into_response()
        }
        Err(e) if e.to_string().contains("UNIQUE") => err_json(StatusCode::CONFLICT, "用户名已存在"),
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, &format!("创建失败: {e}")),
    }
}

async fn admin_user_delete(
    State(st): State<AppState>,
    Extension(ci): Extension<ClientIp>,
    Path(id): Path<i64>,
) -> Response {
    let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
    let uname_op: Option<String> = db
        .query_row("SELECT username FROM users WHERE id=?1", params![id], |r| r.get(0))
        .ok();
    let _ = db.execute("DELETE FROM user_groups WHERE user_id=?1", params![id]);
    let _ = db.execute("DELETE FROM sessions WHERE role='user' AND user_id=?1", params![id]);
    let _ = db.execute("DELETE FROM download_requests WHERE user_id=?1", params![id]);
    let _ = db.execute("DELETE FROM announcement_reads WHERE user_id=?1", params![id]);
    match db.execute("DELETE FROM users WHERE id=?1", params![id]) {
        Ok(0) => err_json(StatusCode::NOT_FOUND, "用户不存在"),
        Ok(_) => {
            if let Some(u) = &uname_op {
                audit_log(&st, &ci.0, "admin", "admin", "删除用户", u, &format!("id={id}（授权与会话失效）"));
            }
            Json(json!({ "ok": true })).into_response()
        }
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, &format!("删除失败: {e}")),
    }
}

// ───────────────────────────── 用户禁用 / 在线会话管理 ─────────────────────────────

#[derive(Deserialize)]
struct DisabledBody {
    disabled: bool,
}

/// 启用/禁用普通用户；禁用时立即吊销其全部会话
async fn admin_user_disabled(
    State(st): State<AppState>,
    Extension(ci): Extension<ClientIp>,
    Path(id): Path<i64>,
    Json(b): Json<DisabledBody>,
) -> Response {
    let uname: Option<String> = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        db.query_row("SELECT username FROM users WHERE id=?1", params![id], |r| r.get(0)).ok()
    };
    let uname = match uname {
        Some(u) => u,
        None => return err_json(StatusCode::NOT_FOUND, "用户不存在"),
    };
    let revoked = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let _ = db.execute("UPDATE users SET disabled=?2 WHERE id=?1", params![id, if b.disabled { 1i64 } else { 0i64 }]);
        if b.disabled {
            db.execute("DELETE FROM sessions WHERE role='user' AND user_id=?1", params![id]).unwrap_or(0)
        } else {
            0
        }
    };
    audit_log(
        &st,
        &ci.0,
        "admin",
        "admin",
        if b.disabled { "禁用用户" } else { "启用用户" },
        &uname,
        &if b.disabled {
            format!("id={id}，账号禁用并吊销 {revoked} 个会话")
        } else {
            format!("id={id}，恢复登录")
        },
    );
    Json(json!({ "ok": true, "disabled": b.disabled, "revoked": revoked })).into_response()
}

/// 强制用户下线：吊销该用户全部会话
async fn admin_user_sessions_revoke(
    State(st): State<AppState>,
    Extension(ci): Extension<ClientIp>,
    Path(id): Path<i64>,
) -> Response {
    let (uname, revoked) = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let uname: Option<String> = db
            .query_row("SELECT username FROM users WHERE id=?1", params![id], |r| r.get(0))
            .ok();
        let revoked = db
            .execute("DELETE FROM sessions WHERE role='user' AND user_id=?1", params![id])
            .unwrap_or(0);
        (uname, revoked)
    };
    match uname {
        None => err_json(StatusCode::NOT_FOUND, "用户不存在"),
        Some(u) => {
            audit_log(
                &st,
                &ci.0,
                "admin",
                "admin",
                "强制下线",
                &u,
                &format!("吊销该用户全部会话 {revoked} 个"),
            );
            Json(json!({ "ok": true, "revoked": revoked })).into_response()
        }
    }
}

/// 在线会话列表（管理员 + 普通用户；token 只返回前 12 位作为标识，不返回完整会话令牌）
async fn admin_sessions_list(State(st): State<AppState>) -> Json<Value> {
    let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
    let now = now_secs();
    let mut out: Vec<Value> = Vec::new();
    if let Ok(mut stmt) = db.prepare(
        "SELECT s.token, s.role, s.user_id, COALESCE(u.username, ''), s.created_at, COALESCE(u.disabled,0)
         FROM sessions s LEFT JOIN users u ON u.id = s.user_id ORDER BY s.created_at DESC LIMIT 300",
    ) {
        if let Ok(iter) = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<i64>>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, i64>(5)?,
            ))
        }) {
            for (token, role, uid, uname, created, disabled) in iter.flatten() {
                let sid: String = token.chars().take(12).collect();
                let username = if !uname.is_empty() {
                    uname
                } else if role == "admin" {
                    "管理员".to_string()
                } else {
                    "（已删除用户）".to_string()
                };
                out.push(json!({
                    "id": sid, "role": role, "user_id": uid, "username": username,
                    "created_at": created, "expires_at": created + 30 * 86400,
                    "expired": now - created >= 30 * 86400, "disabled": disabled != 0
                }));
            }
        }
    }
    Json(json!({ "items": out, "server_time": now }))
}

/// 吊销指定会话（按前 12 位会话标识匹配）
async fn admin_session_revoke(
    State(st): State<AppState>,
    Extension(ci): Extension<ClientIp>,
    Path(id): Path<String>,
) -> Response {
    let sid = id.trim().to_string();
    if sid.len() < 8 || sid.len() > 24 || !sid.chars().all(|c| c.is_ascii_hexdigit()) {
        return err_json(StatusCode::BAD_REQUEST, "无效的会话标识");
    }
    let revoked = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        db.execute("DELETE FROM sessions WHERE token LIKE ?1 || '%'", params![sid]).unwrap_or(0)
    };
    if revoked == 0 {
        return err_json(StatusCode::NOT_FOUND, "会话不存在或已失效");
    }
    audit_log(&st, &ci.0, "admin", "admin", "强制下线", "", &format!("吊销会话 {sid}…（{revoked} 个）"));
    Json(json!({ "ok": true, "revoked": revoked })).into_response()
}

// ───────────────────────────── 回收站（软删除 / 恢复 / 彻底删除） ─────────────────────────────

struct RecycleRow {
    id: i64,
    video_id: String,
    title: String,
    rel: String,
    recycle_path: String,
    path: String,
    deleted_at: i64,
}

fn recycle_dir(st: &AppState) -> PathBuf {
    st.cfg.data.join("recycle")
}

fn mv_recycle_file(src: &FsPath, dst: &FsPath) -> std::io::Result<()> {
    if let Some(parent) = dst.parent() {
        let _ = fs::create_dir_all(parent);
    }
    match fs::rename(src, dst) {
        Ok(()) => Ok(()),
        Err(_) => {
            fs::copy(src, dst)?;
            fs::remove_file(src)?;
            Ok(())
        }
    }
}

/// 把 videos 一行完整序列化为 JSON（回收站快照，用于恢复）
fn video_payload_json(db: &Connection, id: &str) -> Option<Value> {
    db.query_row(
        "SELECT id, path, rel, title, ext, size, mtime, duration, width, height, probed, thumb, added_at,
                group_id, description, tags, year, poster_path, poster_ver, title_custom
         FROM videos WHERE id=?1",
        params![id],
        |r| {
            Ok(json!({
                "id": r.get::<_, String>(0)?, "path": r.get::<_, String>(1)?, "rel": r.get::<_, String>(2)?,
                "title": r.get::<_, String>(3)?, "ext": r.get::<_, String>(4)?, "size": r.get::<_, i64>(5)?,
                "mtime": r.get::<_, i64>(6)?, "duration": r.get::<_, Option<f64>>(7)?,
                "width": r.get::<_, Option<i64>>(8)?, "height": r.get::<_, Option<i64>>(9)?,
                "probed": r.get::<_, i64>(10)?, "thumb": r.get::<_, i64>(11)?,
                "added_at": r.get::<_, i64>(12)?, "group_id": r.get::<_, Option<i64>>(13)?,
                "description": r.get::<_, String>(14)?, "tags": r.get::<_, String>(15)?,
                "year": r.get::<_, Option<i64>>(16)?, "poster_path": r.get::<_, String>(17)?,
                "poster_ver": r.get::<_, i64>(18)?, "title_custom": r.get::<_, i64>(19)?
            }))
        },
    )
    .ok()
}

/// 移入回收站：记录视频快照、把本地文件移到 data/recycle/、从 videos 表移除；
/// 字幕 / 进度 / 收藏 / 缩略图 / 清晰度版本暂留，便于恢复时原样还原
fn soft_delete_video(st: &AppState, id: &str, by: &str) -> Result<Value, String> {
    let (payload, title, rel, ext, size, gid, path) = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let payload = video_payload_json(&db, id).ok_or_else(|| "视频不存在".to_string())?;
        let (title, rel, ext, size, gid, path): (String, String, String, i64, Option<i64>, String) = db
            .query_row(
                "SELECT title, rel, ext, size, group_id, path FROM videos WHERE id=?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
            )
            .map_err(|e| e.to_string())?;
        (payload, title, rel, ext, size, gid, path)
    };
    let now = now_secs();
    let mut recycle_path = String::new();
    if !path.starts_with("s3://") {
        let src = PathBuf::from(&path);
        if src.is_file() {
            let dst = recycle_dir(st).join(format!(
                "{id}.{}",
                if ext.is_empty() { "bin" } else { ext.as_str() }
            ));
            mv_recycle_file(&src, &dst).map_err(|e| format!("移动文件到回收站失败：{e}"))?;
            recycle_path = dst.to_string_lossy().to_string();
        }
    }
let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
    db.execute(
        "INSERT INTO recycle_bin(video_id, title, rel, ext, size, group_id, deleted_by, deleted_at, path, recycle_path, payload)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
            params![id, title, rel, ext, size, gid, by, now, path, recycle_path, payload.to_string()],
        )
        .map_err(|e| {
            if e.to_string().contains("UNIQUE") {
                "该视频已在回收站中".to_string()
            } else {
                format!("写入回收站失败：{e}")
            }
        })?;
    let rid = db.last_insert_rowid();
    let _ = db.execute("DELETE FROM videos WHERE id=?1", params![id]);
    let _ = db.execute("DELETE FROM subtitles WHERE video_id=?1", params![id]);
    let _ = db.execute("DELETE FROM progress WHERE video_id=?1", params![id]);
    let _ = db.execute("DELETE FROM favorites WHERE video_id=?1", params![id]);
    Ok(json!({"recycle_id": rid, "title": title, "recycle_path": recycle_path}))
}

fn remove_poster_files(st: &AppState, id: &str) {
    let dir = st.cfg.data.join("posters");
    let prefix = format!("{id}.");
    if let Ok(rd) = fs::read_dir(&dir) {
        for e in rd.flatten() {
            if e.file_name().to_string_lossy().starts_with(&prefix) {
                let _ = fs::remove_file(e.path());
            }
        }
    }
}

/// 彻底删除回收站条目（回收站文件、缩略图、清晰度版本、海报与关联记录）
fn purge_recycle_item(st: &AppState, rec: &RecycleRow) {
    if !rec.recycle_path.is_empty() {
        let _ = fs::remove_file(&rec.recycle_path);
    }
    let _ = fs::remove_file(st.cfg.data.join("thumbs").join(format!("{}.jpg", rec.video_id)));
    let _ = fs::remove_dir_all(st.cfg.data.join("thumbs").join("preview").join(&rec.video_id));
    purge_variants(st, &rec.video_id);
    remove_poster_files(st, &rec.video_id);
    let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
    let _ = db.execute("DELETE FROM subtitles WHERE video_id=?1", params![rec.video_id]);
    let _ = db.execute("DELETE FROM progress WHERE video_id=?1", params![rec.video_id]);
    let _ = db.execute("DELETE FROM favorites WHERE video_id=?1", params![rec.video_id]);
    let _ = db.execute("DELETE FROM recycle_bin WHERE id=?1", params![rec.id]);
}

async fn admin_recycle_list(State(st): State<AppState>) -> Json<Value> {
    let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
    let keep_days = task_i64(&db, "task_recycle_keep_days", 30).clamp(1, 3650);
    let mut items: Vec<Value> = Vec::new();
    let mut total_size = 0i64;
    if let Ok(mut stmt) = db.prepare(
        "SELECT r.id, r.video_id, r.title, r.rel, r.ext, r.size, r.group_id, COALESCE(g.name, ''),
                r.deleted_by, r.deleted_at, r.path, r.recycle_path
         FROM recycle_bin r LEFT JOIN groups g ON g.id = r.group_id
         ORDER BY r.deleted_at DESC, r.id DESC",
    ) {
        if let Ok(iter) = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, i64>(5)?,
                r.get::<_, Option<i64>>(6)?,
                r.get::<_, String>(7)?,
                r.get::<_, String>(8)?,
                r.get::<_, i64>(9)?,
                r.get::<_, String>(10)?,
                r.get::<_, String>(11)?,
            ))
        }) {
            for (id, vid, title, rel, ext, size, gid, gname, by, at, path, rpath) in iter.flatten() {
                let external = path.starts_with("s3://");
                let has_file = external || (!rpath.is_empty() && FsPath::new(&rpath).is_file());
                total_size += size;
                items.push(json!({
                    "id": id, "video_id": vid, "title": title, "rel": rel, "ext": ext, "size": size,
                    "group_id": gid, "group_name": gname, "deleted_by": by, "deleted_at": at,
                    "has_file": has_file, "external": external
                }));
            }
        }
    }
    Json(json!({"items": items, "total_size": total_size, "keep_days": keep_days}))
}

async fn admin_recycle_restore(
    State(st): State<AppState>,
    Extension(ci): Extension<ClientIp>,
    Path(id): Path<i64>,
) -> Response {
    let rec: Option<(String, String, String, String, String)> = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        db.query_row(
            "SELECT video_id, path, recycle_path, title, payload FROM recycle_bin WHERE id=?1",
            params![id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .ok()
    };
    let (video_id, path, recycle_path, title, payload) = match rec {
        Some(x) => x,
        None => return err_json(StatusCode::NOT_FOUND, "回收站条目不存在"),
    };
    {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let exists: i64 = db
            .query_row("SELECT COUNT(*) FROM videos WHERE id=?1", params![video_id], |r| r.get(0))
            .unwrap_or(0);
        if exists > 0 {
            return err_json(StatusCode::CONFLICT, "该视频已重新入库，无法从回收站恢复");
        }
    }
    if !recycle_path.is_empty() {
        let src = PathBuf::from(&recycle_path);
        if !src.is_file() {
            return err_json(StatusCode::CONFLICT, "回收站中的文件已丢失，无法恢复（可彻底删除该条目）");
        }
        let dst = PathBuf::from(&path);
        if dst.exists() {
            return err_json(StatusCode::CONFLICT, "原位置已存在同名文件，无法恢复（请先移走该文件）");
        }
        if let Err(e) = mv_recycle_file(&src, &dst) {
            return err_json(StatusCode::INTERNAL_SERVER_ERROR, &format!("文件移回失败：{e}"));
        }
    }
    let v: Value = match serde_json::from_str(&payload) {
        Ok(v) => v,
        Err(_) => {
            if !recycle_path.is_empty() {
                let _ = mv_recycle_file(FsPath::new(&path), FsPath::new(&recycle_path));
            }
            return err_json(StatusCode::INTERNAL_SERVER_ERROR, "回收站记录损坏，无法恢复");
        }
    };
    let sv = |k: &str| v[k].as_str().unwrap_or("").to_string();
    let iv = |k: &str| v[k].as_i64().unwrap_or(0);
    let ins = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        db.execute(
            "INSERT INTO videos(id, path, rel, title, ext, size, mtime, duration, width, height, probed, thumb, added_at,
                 group_id, description, tags, year, poster_path, poster_ver, title_custom)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20)",
            params![
                sv("id"), sv("path"), sv("rel"), sv("title"), sv("ext"), iv("size"), iv("mtime"),
                v["duration"].as_f64(), v["width"].as_i64(), v["height"].as_i64(),
                iv("probed"), iv("thumb"), iv("added_at"), v["group_id"].as_i64(),
                sv("description"), sv("tags"), v["year"].as_i64(), sv("poster_path"), iv("poster_ver"), iv("title_custom")
            ],
        )
        .map_err(|e| e.to_string())
    };
    if let Err(e) = ins {
        if !recycle_path.is_empty() {
            let _ = mv_recycle_file(FsPath::new(&path), FsPath::new(&recycle_path));
        }
        return err_json(StatusCode::INTERNAL_SERVER_ERROR, &format!("恢复失败：{e}"));
    }
    {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let _ = db.execute("DELETE FROM recycle_bin WHERE id=?1", params![id]);
    }
    audit_log(&st, &ci.0, "admin", "admin", "从回收站恢复", &title, &format!("{video_id} · {path}"));
    Json(json!({"ok": true, "video_id": video_id, "title": title})).into_response()
}

async fn admin_recycle_purge(
    State(st): State<AppState>,
    Extension(ci): Extension<ClientIp>,
    Path(id): Path<i64>,
) -> Response {
    let rec: Option<RecycleRow> = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        db.query_row(
            "SELECT id, video_id, title, rel, recycle_path, path, deleted_at FROM recycle_bin WHERE id=?1",
            params![id],
            |r| {
                Ok(RecycleRow {
                    id: r.get(0)?,
                    video_id: r.get(1)?,
                    title: r.get(2)?,
                    rel: r.get(3)?,
                    recycle_path: r.get(4)?,
                    path: r.get(5)?,
                    deleted_at: r.get(6)?,
                })
            },
        )
        .ok()
    };
    match rec {
        None => err_json(StatusCode::NOT_FOUND, "回收站条目不存在"),
        Some(rec) => {
            let st2 = st.clone();
            let rec2 = RecycleRow { id: rec.id, video_id: rec.video_id.clone(), title: rec.title.clone(), rel: rec.rel.clone(), recycle_path: rec.recycle_path.clone(), path: rec.path.clone(), deleted_at: rec.deleted_at };
            let _ = tokio::task::spawn_blocking(move || purge_recycle_item(&st2, &rec2)).await;
            audit_log(&st, &ci.0, "admin", "admin", "彻底删除视频", &rec.title, &format!("（回收站）{} · {}", rec.video_id, rec.rel));
            Json(json!({"ok": true})).into_response()
        }
    }
}

// ───────────────────────────── 备份与恢复（数据库快照 + 品牌/海报文件） ─────────────────────────────

fn backup_dir(st: &AppState) -> PathBuf {
    st.cfg.data.join("backups")
}

/// 备份文件名：backup-YYYYMMDD-HHMMSS.tar.gz（长度 29）
fn valid_backup_name(name: &str) -> bool {
    let b = name.as_bytes();
    b.len() == 29
        && name.starts_with("backup-")
        && name.ends_with(".tar.gz")
        && b[7..15].iter().all(|c| c.is_ascii_digit())
        && b[15] == b'-'
        && b[16..22].iter().all(|c| c.is_ascii_digit())
}

/// 备份列表，按文件名倒序（最新在前），返回 (name, size, mtime)
fn list_backups(st: &AppState) -> Vec<(String, i64, i64)> {
    let dir = backup_dir(st);
    let mut v: Vec<(String, i64, i64)> = Vec::new();
    if let Ok(rd) = fs::read_dir(&dir) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if valid_backup_name(&name) {
                if let Ok(md) = e.metadata() {
                    let mt = md
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map(|d| d.as_secs() as i64)
                        .unwrap_or(0);
                    v.push((name, md.len() as i64, mt));
                }
            }
        }
    }
    v.sort_by(|a, b| b.0.cmp(&a.0));
    v
}

/// 创建备份：VACUUM INTO 一致性快照 + manifest + branding/posters，打成 .tar.gz，并按 keep 清理最旧备份
fn create_backup(st: &AppState, keep: usize) -> Result<Value, String> {
    let _mu = st.maint_mu.lock().unwrap_or_else(|p| p.into_inner());
    let dir = backup_dir(st);
    fs::create_dir_all(&dir).map_err(|e| format!("创建备份目录失败：{e}"))?;
    let (stamp, counts) = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let stamp: String = db
            .query_row("SELECT strftime('%Y%m%d-%H%M%S','now','localtime')", [], |r| r.get(0))
            .map_err(|e| e.to_string())?;
        let c: (i64, i64, i64) = db
            .query_row(
                "SELECT (SELECT COUNT(*) FROM videos), (SELECT COUNT(*) FROM users), (SELECT COUNT(*) FROM groups)",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap_or((0, 0, 0));
        (stamp, c)
    };
    let name = format!("backup-{stamp}.tar.gz");
    let target = dir.join(&name);
    if target.exists() {
        return Err("同一秒内已创建过备份，请稍后重试".into());
    }
    let tmp = st.cfg.data.join(format!("backup-tmp-{stamp}"));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).map_err(|e| format!("创建临时目录失败：{e}"))?;
    let tmp_db = tmp.join("videohub.db");
    {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let snap = format!("VACUUM INTO '{}'", tmp_db.to_string_lossy().replace('\'', "''"));
        if let Err(e) = db.execute_batch(&snap) {
            let _ = fs::remove_dir_all(&tmp);
            return Err(format!("数据库快照失败：{e}"));
        }
    }
    let manifest = json!({
        "app": "videohub", "version": VERSION, "created_at": now_secs(), "created_local": stamp,
        "videos": counts.0, "users": counts.1, "groups": counts.2,
        "includes": ["videohub.db", "manifest.json", "branding/", "posters/"]
    });
    let _ = fs::write(tmp.join("manifest.json"), manifest.to_string());
    for sub in ["branding", "posters"] {
        let from = st.cfg.data.join(sub);
        let to = tmp.join(sub);
        let _ = fs::create_dir_all(&to);
        if let Ok(rd) = fs::read_dir(&from) {
            for e in rd.flatten() {
                if e.path().is_file() {
                    let _ = fs::copy(e.path(), to.join(e.file_name()));
                }
            }
        }
    }
    let out = std::process::Command::new("tar")
        .arg("-czf")
        .arg(&target)
        .arg("-C")
        .arg(&tmp)
        .arg(".")
        .output();
    let _ = fs::remove_dir_all(&tmp);
    match out {
        Ok(o) if o.status.success() => {}
        Ok(o) => {
            let _ = fs::remove_file(&target);
            return Err(format!(
                "tar 打包失败：{}",
                String::from_utf8_lossy(&o.stderr).trim()
            ));
        }
        Err(e) => {
            let _ = fs::remove_file(&target);
            return Err(format!("无法执行 tar：{e}"));
        }
    }
    let size = fs::metadata(&target).map(|m| m.len() as i64).unwrap_or(0);
    // 保留最近 keep 份（列表已按文件名倒序）
    let keep = keep.clamp(1, 50);
    let list = list_backups(st);
    for (i, (n, _, _)) in list.iter().enumerate() {
        if i >= keep {
            let _ = fs::remove_file(dir.join(n));
        }
    }
    Ok(json!({"ok": true, "name": name, "size": size, "kept": keep}))
}

async fn admin_backup_list(State(st): State<AppState>) -> Json<Value> {
    let items: Vec<Value> = list_backups(&st)
        .into_iter()
        .map(|(n, s, m)| json!({"name": n, "size": s, "mtime": m}))
        .collect();
    let total: i64 = items.iter().filter_map(|x| x["size"].as_i64()).sum();
    Json(json!({"items": items, "total_size": total}))
}

async fn admin_backup_create(State(st): State<AppState>, Extension(ci): Extension<ClientIp>) -> Response {
    let keep = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        task_i64(&db, "task_backup_keep", 7).clamp(1, 50) as usize
    };
    let st2 = st.clone();
    match tokio::task::spawn_blocking(move || create_backup(&st2, keep)).await {
        Ok(Ok(v)) => {
            audit_log(
                &st,
                &ci.0,
                "admin",
                "admin",
                "创建备份",
                v["name"].as_str().unwrap_or(""),
                &format!(
                    "大小 {}（保留最近 {} 份）",
                    fmt_bytes(v["size"].as_i64().unwrap_or(0)),
                    v["kept"]
                ),
            );
            Json(v).into_response()
        }
        Ok(Err(e)) => err_json(StatusCode::INTERNAL_SERVER_ERROR, &e),
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, &format!("备份任务异常：{e}")),
    }
}

async fn admin_backup_download(
    State(st): State<AppState>,
    Path(name): Path<String>,
) -> Response {
    if !valid_backup_name(&name) {
        return err_json(StatusCode::BAD_REQUEST, "无效的备份文件名");
    }
    let p = backup_dir(&st).join(&name);
    match tokio::fs::read(&p).await {
        Ok(bytes) => Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/gzip")
            .header(header::CONTENT_DISPOSITION, format!("attachment; filename=\"{name}\""))
            .header(header::CACHE_CONTROL, "no-store")
            .body(Body::from(bytes))
            .unwrap(),
        Err(_) => err_json(StatusCode::NOT_FOUND, "备份不存在"),
    }
}

async fn admin_backup_delete(
    State(st): State<AppState>,
    Extension(ci): Extension<ClientIp>,
    Path(name): Path<String>,
) -> Response {
    if !valid_backup_name(&name) {
        return err_json(StatusCode::BAD_REQUEST, "无效的备份文件名");
    }
    let p = backup_dir(&st).join(&name);
    if !p.is_file() {
        return err_json(StatusCode::NOT_FOUND, "备份不存在");
    }
    match tokio::fs::remove_file(&p).await {
        Ok(()) => {
            audit_log(&st, &ci.0, "admin", "admin", "删除备份", &name, "");
            Json(json!({"ok": true})).into_response()
        }
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, &format!("删除失败：{e}")),
    }
}

/// 恢复备份：校验 → 解压到临时目录 → integrity_check / 迁移 → 当前库另存 .bak → 替换数据库并重开连接
/// → 覆盖品牌与海报文件 → 清空登录限速/验证码/上传票据等内存态。恢复后旧会话以备份内为准，需重新登录。
fn do_restore_backup(st: &AppState, name: &str, ip: &str) -> Result<Value, String> {
    let _mu = st.maint_mu.lock().unwrap_or_else(|p| p.into_inner());
    let src = backup_dir(st).join(name);
    if !src.is_file() {
        return Err("备份不存在".into());
    }
    let tmp = st.cfg.data.join(format!("restore-tmp-{}", now_secs()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).map_err(|e| format!("创建临时目录失败：{e}"))?;
    let cleanup = |dir: &FsPath| {
        let _ = fs::remove_dir_all(dir);
    };
    let out = std::process::Command::new("tar")
        .arg("-xzf")
        .arg(&src)
        .arg("-C")
        .arg(&tmp)
        .output();
    match out {
        Ok(o) if o.status.success() => {}
        Ok(o) => {
            cleanup(&tmp);
            return Err(format!(
                "解压备份失败：{}",
                String::from_utf8_lossy(&o.stderr).trim()
            ));
        }
        Err(e) => {
            cleanup(&tmp);
            return Err(format!("无法执行 tar：{e}"));
        }
    }
    let tmp_db = tmp.join("videohub.db");
    if !tmp_db.is_file() {
        cleanup(&tmp);
        return Err("备份中缺少 videohub.db".into());
    }
    // 校验完整性并对老备份自动迁移 schema
    {
        let conn = match open_db(&tmp_db) {
            Ok(c) => c,
            Err(e) => {
                cleanup(&tmp);
                return Err(format!("备份数据库无法打开：{e}"));
            }
        };
        let ok: String = conn
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .unwrap_or_default();
        if ok != "ok" {
            cleanup(&tmp);
            return Err(format!("备份数据库完整性校验失败：{ok}"));
        }
        let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); PRAGMA journal_mode=DELETE;");
    }
    // 覆盖品牌 LOGO/主题背景与海报
    let mut files_copied = 0usize;
    for sub in ["branding", "posters"] {
        let from = tmp.join(sub);
        if !from.is_dir() {
            continue;
        }
        let to = st.cfg.data.join(sub);
        let _ = fs::create_dir_all(&to);
        if let Ok(rd) = fs::read_dir(&from) {
            for e in rd.flatten() {
                if e.path().is_file() && fs::copy(e.path(), to.join(e.file_name())).is_ok() {
                    files_copied += 1;
                }
            }
        }
    }
    let main_db = st.cfg.data.join("videohub.db");
    {
        let mut guard = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let _ = guard.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
        let _ = fs::copy(&main_db, st.cfg.data.join("videohub.db.bak"));
        // 释放旧连接（换成内存连接，drop 旧连接即关闭文件）
        match Connection::open_in_memory() {
            Ok(c) => *guard = c,
            Err(e) => {
                cleanup(&tmp);
                return Err(format!("关闭旧数据库失败：{e}"));
            }
        }
        let _ = fs::remove_file(st.cfg.data.join("videohub.db-wal"));
        let _ = fs::remove_file(st.cfg.data.join("videohub.db-shm"));
        if let Err(e) = fs::copy(&tmp_db, &main_db) {
            cleanup(&tmp);
            return Err(format!("写入恢复数据失败：{e}"));
        }
        match open_db(&main_db) {
            Ok(c) => *guard = c,
            Err(e) => return Err(format!("恢复后的数据库无法打开：{e}（请用 data/videohub.db.bak 手工恢复）")),
        }
    }
    cleanup(&tmp);
    harden_data_permissions(&st.cfg);
    st.login_guard.lock().unwrap_or_else(|p| p.into_inner()).clear();
    st.captchas.lock().unwrap_or_else(|p| p.into_inner()).clear();
    st.tickets.lock().unwrap_or_else(|p| p.into_inner()).clear();
    audit_log(
        st,
        ip,
        "admin",
        "admin",
        "恢复备份",
        name,
        "已恢复数据库与品牌/海报文件；原库保留为 data/videohub.db.bak，请重新登录",
    );
    Ok(json!({
        "ok": true, "restored": true, "relogin_required": true, "files_copied": files_copied,
        "message": "恢复成功，请重新登录"
    }))
}

async fn admin_backup_restore(
    State(st): State<AppState>,
    Extension(ci): Extension<ClientIp>,
    Path(name): Path<String>,
) -> Response {
    if !valid_backup_name(&name) {
        return err_json(StatusCode::BAD_REQUEST, "无效的备份文件名");
    }
    if !backup_dir(&st).join(&name).is_file() {
        return err_json(StatusCode::NOT_FOUND, "备份不存在");
    }
    let st2 = st.clone();
    let name2 = name.clone();
    let ip = ci.0.clone();
    match tokio::task::spawn_blocking(move || do_restore_backup(&st2, &name2, &ip)).await {
        Ok(Ok(v)) => Json(v).into_response(),
        Ok(Err(e)) => err_json(StatusCode::INTERNAL_SERVER_ERROR, &e),
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, &format!("恢复任务异常：{e}")),
    }
}

// ───────────────────────────── API 令牌（脚本 / 自动化访问，管理员级） ─────────────────────────────

async fn admin_tokens_list(State(st): State<AppState>) -> Json<Value> {
    let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
    let mut items: Vec<Value> = Vec::new();
    if let Ok(mut stmt) = db.prepare(
        "SELECT id, name, prefix, created_at, last_used_at, revoked FROM api_tokens ORDER BY id DESC LIMIT 200",
    ) {
        if let Ok(iter) = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, i64>(5)?,
            ))
        }) {
            for (id, name, prefix, created, last, revoked) in iter.flatten() {
                items.push(json!({
                    "id": id, "name": name, "prefix": prefix, "created_at": created,
                    "last_used_at": last, "revoked": revoked != 0
                }));
            }
        }
    }
    Json(json!({ "items": items }))
}

#[derive(Deserialize)]
struct TokenBody {
    #[serde(default)]
    name: Option<String>,
}

/// 创建 API 令牌（仅显示一次完整值；数据库只存 SHA-256 哈希）
async fn admin_token_create(
    State(st): State<AppState>,
    Extension(ci): Extension<ClientIp>,
    Json(b): Json<TokenBody>,
) -> Response {
    let name = b.name.unwrap_or_default().trim().to_string();
    if char_len(&name) > 40 {
        return err_json(StatusCode::BAD_REQUEST, "令牌名称最多 40 个字符");
    }
    let name = if name.is_empty() { "未命名令牌".to_string() } else { name };
    let token = format!("vh_{}", random_token());
    let hash = sha256_hex(token.as_bytes());
    let prefix: String = token.chars().take(14).collect();
    let now = now_secs();
    let id = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let _ = db.execute(
            "INSERT INTO api_tokens(name, token_hash, prefix, created_at) VALUES(?1,?2,?3,?4)",
            params![name, hash, prefix, now],
        );
        db.last_insert_rowid()
    };
    audit_log(&st, &ci.0, "admin", "admin", "创建API令牌", &name, &format!("{prefix}…（仅显示一次）"));
    Json(json!({
        "ok": true, "token": token,
        "item": { "id": id, "name": name, "prefix": prefix, "created_at": now, "last_used_at": 0, "revoked": false }
    }))
    .into_response()
}

async fn admin_token_revoke(
    State(st): State<AppState>,
    Extension(ci): Extension<ClientIp>,
    Path(id): Path<i64>,
) -> Response {
    let (name, changed) = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let name: Option<String> = db
            .query_row("SELECT name FROM api_tokens WHERE id=?1", params![id], |r| r.get(0))
            .ok();
        let ch = db.execute("UPDATE api_tokens SET revoked=1 WHERE id=?1", params![id]).unwrap_or(0);
        (name.unwrap_or_default(), ch)
    };
    if changed == 0 {
        return err_json(StatusCode::NOT_FOUND, "令牌不存在");
    }
    audit_log(&st, &ci.0, "admin", "admin", "撤销API令牌", &name, &format!("id={id} 已失效"));
    Json(json!({"ok": true})).into_response()
}

// ───────────────────────────── 管理员 TOTP 二次验证（RFC 6238：SHA-1 / 30 秒 / 6 位） ─────────────────────────────

fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    let mut msg = data.to_vec();
    let bit_len = (data.len() as u64) * 8;
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in msg.chunks(64) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([chunk[i * 4], chunk[i * 4 + 1], chunk[i * 4 + 2], chunk[i * 4 + 3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h[0], h[1], h[2], h[3], h[4]);
        for i in 0..80 {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDC),
                _ => (b ^ c ^ d, 0xCA62C1D6),
            };
            let temp = a.rotate_left(5).wrapping_add(f).wrapping_add(e).wrapping_add(k).wrapping_add(w[i]);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }
    let mut out = [0u8; 20];
    for i in 0..5 {
        out[i * 4..i * 4 + 4].copy_from_slice(&h[i].to_be_bytes());
    }
    out
}

fn hmac_sha1(key: &[u8], data: &[u8]) -> [u8; 20] {
    let mut k = [0u8; 64];
    if key.len() > 64 {
        let d = sha1(key);
        k[..20].copy_from_slice(&d);
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut inner = Vec::with_capacity(64 + data.len());
    for &b in &k {
        inner.push(b ^ 0x36);
    }
    inner.extend_from_slice(data);
    let ih = sha1(&inner);
    let mut outer = Vec::with_capacity(64 + 20);
    for &b in &k {
        outer.push(b ^ 0x5c);
    }
    outer.extend_from_slice(&ih);
    sha1(&outer)
}

const B32_ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";

fn base32_encode(data: &[u8]) -> String {
    let mut out = String::new();
    let mut buf: u32 = 0;
    let mut bits = 0;
    for &b in data {
        buf = (buf << 8) | b as u32;
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(B32_ALPHABET[((buf >> bits) & 31) as usize] as char);
        }
    }
    if bits > 0 {
        out.push(B32_ALPHABET[((buf << (5 - bits)) & 31) as usize] as char);
    }
    out
}

fn base32_decode(s: &str) -> Option<Vec<u8>> {
    let mut buf: u32 = 0;
    let mut bits = 0;
    let mut out = Vec::new();
    for c in s.chars() {
        if c == '=' || c == ' ' || c == '-' {
            continue;
        }
        let up = c.to_ascii_uppercase() as char;
        let v = B32_ALPHABET.iter().position(|&x| x as char == up)? as u32;
        buf = (buf << 5) | v;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xff) as u8);
        }
    }
    Some(out)
}

fn totp_code_at(secret_b32: &str, step: u64) -> Option<String> {
    let key = base32_decode(secret_b32)?;
    let h = hmac_sha1(&key, &step.to_be_bytes());
    let off = (h[19] & 0x0f) as usize;
    let bin = ((h[off] as u32 & 0x7f) << 24)
        | ((h[off + 1] as u32) << 16)
        | ((h[off + 2] as u32) << 8)
        | (h[off + 3] as u32);
    Some(format!("{:06}", bin % 1_000_000))
}

/// 校验 6 位动态码（前 1 / 当前 / 后 1 个 30 秒窗口），返回匹配的 step 以便拒绝同一步重放
fn totp_match_step(secret_b32: &str, code: &str) -> Option<u64> {
    let code = code.trim();
    if code.len() != 6 || !code.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let now_step = (now_secs().max(0) as u64) / 30;
    for delta in [-1i64, 0, 1] {
        let stp = (now_step as i64 + delta) as u64;
        if totp_code_at(secret_b32, stp).as_deref() == Some(code) {
            return Some(stp);
        }
    }
    None
}

fn admin_2fa_state(db: &Connection) -> (bool, String, u64) {
    let enabled = setting_get(db, "admin_totp_enabled").map(|v| v == "1").unwrap_or(false);
    let secret = setting_get(db, "admin_totp_secret").unwrap_or_default();
    let last = setting_get(db, "admin_totp_last_step").and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
    if secret.is_empty() {
        return (false, secret, last);
    }
    (enabled, secret, last)
}

fn gen_totp_secret() -> String {
    let hex = random_token();
    let bytes: Vec<u8> = (0..20)
        .map(|i| u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).unwrap_or(0))
        .collect();
    base32_encode(&bytes)
}

fn totp_otpauth_uri(secret: &str) -> String {
    format!("otpauth://totp/VideoHub:admin?secret={secret}&issuer=VideoHub&algorithm=SHA1&digits=6&period=30")
}

/// 公开信息只需知道是否开启（不泄露密钥）
fn admin_2fa_enabled(st: &AppState) -> bool {
    let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
    admin_2fa_state(&db).0
}

async fn admin_2fa_get(State(st): State<AppState>) -> Json<Value> {
    let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
    let (enabled, secret, _) = admin_2fa_state(&db);
    Json(json!({"enabled": enabled, "secret": if enabled { String::new() } else { secret }}))
}

async fn admin_2fa_setup(State(st): State<AppState>, Extension(ci): Extension<ClientIp>) -> Response {
    {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        if admin_2fa_state(&db).0 {
            return err_json(StatusCode::CONFLICT, "已启用二次验证，请先关闭后再重新生成密钥");
        }
    }
    let secret = gen_totp_secret();
    {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let _ = setting_set(&db, "admin_totp_secret", &secret);
        let _ = setting_set(&db, "admin_totp_enabled", "0");
        let _ = setting_set(&db, "admin_totp_last_step", "0");
    }
    audit_log(&st, &ci.0, "admin", "admin", "重置二次验证密钥", "", "已生成新的 TOTP 密钥（尚未启用）");
    Json(json!({"ok": true, "secret": secret, "otpauth": totp_otpauth_uri(&secret)})).into_response()
}

#[derive(Deserialize)]
struct OtpBody {
    #[serde(default)]
    code: String,
}

async fn admin_2fa_enable(
    State(st): State<AppState>,
    Extension(ci): Extension<ClientIp>,
    Json(b): Json<OtpBody>,
) -> Response {
    let (enabled, secret, last) = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        admin_2fa_state(&db)
    };
    if enabled {
        return err_json(StatusCode::CONFLICT, "二次验证已启用");
    }
    if secret.is_empty() {
        return err_json(StatusCode::BAD_REQUEST, "请先生成二次验证密钥");
    }
    match totp_match_step(&secret, &b.code) {
        Some(step) if step > last => {
            let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
            let _ = setting_set(&db, "admin_totp_enabled", "1");
            let _ = setting_set(&db, "admin_totp_last_step", &step.to_string());
            drop(db);
            audit_log(&st, &ci.0, "admin", "admin", "启用二次验证", "", "管理员登录需填写 6 位动态验证码");
            Json(json!({"ok": true, "enabled": true})).into_response()
        }
        _ => err_json(StatusCode::BAD_REQUEST, "验证码错误或已使用，请用验证器 App 重新生成"),
    }
}

async fn admin_2fa_disable(
    State(st): State<AppState>,
    Extension(ci): Extension<ClientIp>,
    Json(b): Json<OtpBody>,
) -> Response {
    let (enabled, secret, _last) = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        admin_2fa_state(&db)
    };
    if !enabled {
        return err_json(StatusCode::BAD_REQUEST, "二次验证未启用");
    }
    // 关闭只需当前有效动态码（不再校验防重放步进，便于刚启用后立即关闭）
    if totp_match_step(&secret, &b.code).is_none() {
        return err_json(StatusCode::BAD_REQUEST, "验证码错误或已失效");
    }
    {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let _ = setting_set(&db, "admin_totp_enabled", "0");
        let _ = setting_set(&db, "admin_totp_secret", "");
        let _ = db.execute("DELETE FROM settings WHERE key='admin_totp_last_step'", []);
    }
    audit_log(&st, &ci.0, "admin", "admin", "关闭二次验证", "", "已关闭管理员登录 TOTP");
    Json(json!({"ok": true, "enabled": false})).into_response()
}

// ───────────────────────────── 片库查重（同大小 / 同标题） ─────────────────────────────

#[derive(Clone)]
struct DupVideo {
    id: String,
    title: String,
    rel: String,
    size: i64,
    duration: Option<f64>,
    group_id: Option<i64>,
    group_name: String,
    remote: bool,
}

impl DupVideo {
    fn to_json(&self) -> Value {
        json!({
            "id": self.id, "title": self.title, "rel": self.rel, "size": self.size, "duration": self.duration,
            "group_id": self.group_id,
            "group_name": if self.group_name.is_empty() { "未分组" } else { self.group_name.as_str() },
            "remote": self.remote
        })
    }
}

fn dup_title_norm(t: &str) -> String {
    t.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

fn dup_add_group(reason: &str, list: &[DupVideo], groups: &mut Vec<Value>, seen: &mut HashSet<String>) {
    let mut ids: Vec<String> = list.iter().map(|d| d.id.clone()).collect();
    ids.sort();
    if !seen.insert(ids.join(",")) {
        return;
    }
    groups.push(json!({
        "reason": reason,
        "videos": list.iter().map(|d| d.to_json()).collect::<Vec<_>>()
    }));
}

async fn admin_duplicates(State(st): State<AppState>) -> Json<Value> {
    let rows: Vec<DupVideo> = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let mut out: Vec<DupVideo> = Vec::new();
        if let Ok(mut stmt) = db.prepare(
            "SELECT v.id, v.title, v.rel, v.size, v.duration, v.group_id, COALESCE(g.name,''), v.path
             FROM videos v LEFT JOIN groups g ON g.id=v.group_id ORDER BY v.rel",
        ) {
            if let Ok(iter) = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, Option<f64>>(4)?,
                    r.get::<_, Option<i64>>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, String>(7)?,
                ))
            }) {
                for (id, title, rel, size, dur, gid, gname, path) in iter.flatten() {
                    out.push(DupVideo {
                        id,
                        title,
                        rel,
                        size,
                        duration: dur,
                        group_id: gid,
                        group_name: gname,
                        remote: path.starts_with("s3://"),
                    });
                }
            }
        }
        out
    };
    let mut groups: Vec<Value> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    // 1) 同大小（字节完全一致）
    let mut by_size: HashMap<i64, Vec<DupVideo>> = HashMap::new();
    for d in &rows {
        if d.size > 0 {
            by_size.entry(d.size).or_default().push(d.clone());
        }
    }
    let mut size_groups: Vec<(i64, Vec<DupVideo>)> = by_size.into_iter().filter(|(_, v)| v.len() > 1).collect();
    size_groups.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then(b.0.cmp(&a.0)));
    for (_, list) in &size_groups {
        dup_add_group("同大小（字节完全一致）", list, &mut groups, &mut seen);
    }
    // 2) 同标题（忽略符号与大小写）
    let mut by_title: HashMap<String, Vec<DupVideo>> = HashMap::new();
    for d in &rows {
        let k = dup_title_norm(&d.title);
        if k.chars().count() >= 2 {
            by_title.entry(k).or_default().push(d.clone());
        }
    }
    let mut title_groups: Vec<Vec<DupVideo>> = by_title.into_values().filter(|v| v.len() > 1).collect();
    title_groups.sort_by(|a, b| b.len().cmp(&a.len()));
    for list in &title_groups {
        dup_add_group("标题相同（忽略符号与大小写）", list, &mut groups, &mut seen);
    }
    let total_videos: usize = groups
        .iter()
        .map(|g| g["videos"].as_array().map(|a| a.len()).unwrap_or(0))
        .sum();
    Json(json!({"groups": groups, "total_groups": groups.len(), "total_videos": total_videos}))
}

// ───────────────────────────── 字幕上传 / 删除（与视频同目录的侧车字幕文件） ─────────────────────────────

fn list_subs_json(db: &Connection, id: &str) -> Vec<Value> {
    let mut out = Vec::new();
    if let Ok(mut stmt) = db.prepare("SELECT idx, label, lang FROM subtitles WHERE video_id=?1 ORDER BY idx") {
        if let Ok(iter) = stmt.query_map(params![id], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
        }) {
            for (idx, label, lang) in iter.flatten() {
                out.push(json!({"idx": idx, "label": label, "lang": lang}));
            }
        }
    }
    out
}

/// 重新扫描某视频的同目录外挂字幕并重建 subtitles 表
fn refresh_subtitles_for(db: &Connection, id: &str, vpath: &str) {
    let subs = find_subtitles(FsPath::new(vpath));
    let _ = db.execute("DELETE FROM subtitles WHERE video_id=?1", params![id]);
    for (i, s) in subs.iter().enumerate() {
        let _ = db.execute(
            "INSERT OR REPLACE INTO subtitles(video_id, idx, path, label, lang, ext) VALUES(?1,?2,?3,?4,?5,?6)",
            params![id, i as i64, s.path, s.label, s.lang, s.ext],
        );
    }
}

async fn admin_video_subtitle_upload(
    State(st): State<AppState>,
    Extension(ci): Extension<ClientIp>,
    Path(id): Path<String>,
    mut mp: Multipart,
) -> Response {
    let vinfo: Option<(String, String)> = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        db.query_row("SELECT path, title FROM videos WHERE id=?1", params![id], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .ok()
    };
    let (vpath, vtitle) = match vinfo {
        Some(x) => x,
        None => return err_json(StatusCode::NOT_FOUND, "视频不存在"),
    };
    if vpath.starts_with("s3://") {
        return err_json(StatusCode::BAD_REQUEST, "对象存储视频不支持上传外挂字幕");
    }
    let mut data: Vec<u8> = Vec::new();
    let mut orig_name = String::new();
    let mut lang = String::new();
    let mut label = String::new();
    let mut got = false;
    loop {
        let mut field = match mp.next_field().await {
            Ok(Some(f)) => f,
            Ok(None) => break,
            Err(e) => return err_json(StatusCode::BAD_REQUEST, &format!("上传数据解析失败: {e}")),
        };
        let fname = field.name().unwrap_or("").to_string();
        let ofn = field.file_name().map(|s| s.to_string());
        if let Some(ofn) = ofn {
            got = true;
            orig_name = ofn;
            loop {
                match field.chunk().await {
                    Ok(Some(ch)) => {
                        if data.len() + ch.len() > 2 * 1024 * 1024 {
                            return err_json(StatusCode::BAD_REQUEST, "字幕文件不能超过 2 MB");
                        }
                        data.extend_from_slice(&ch);
                    }
                    Ok(None) => break,
                    Err(e) => return err_json(StatusCode::BAD_REQUEST, &format!("传输中断: {e}")),
                }
            }
        } else {
            let txt = field.text().await.unwrap_or_default();
            match fname.as_str() {
                "lang" => lang = txt,
                "label" => label = txt,
                _ => {}
            }
        }
    }
    if !got || data.is_empty() {
        return err_json(StatusCode::BAD_REQUEST, "请选择字幕文件（.srt / .vtt / .ass / .ssa）");
    }
    let ext = FsPath::new(&orig_name)
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    if !SUB_EXTS.contains(&ext.as_str()) {
        return err_json(StatusCode::BAD_REQUEST, "字幕仅支持 .srt / .vtt / .ass / .ssa");
    }
    let lang = lang.trim().to_lowercase().replace(' ', "-");
    if lang.is_empty()
        || lang.len() > 12
        || !lang.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return err_json(StatusCode::BAD_REQUEST, "语言代码需为 1–12 位字母/数字（如 zh、en、ja、zh-Hant）");
    }
    let decoded = decode_text(&data);
    if decoded.trim().is_empty() {
        return err_json(StatusCode::BAD_REQUEST, "字幕文件内容为空或无法解码");
    }
    let (auto_label, _) = lang_label(&lang);
    let label_in = label.trim().to_string();
    if char_len(&label_in) > 40 {
        return err_json(StatusCode::BAD_REQUEST, "字幕显示名称最多 40 字");
    }
    let label = if label_in.is_empty() { auto_label } else { label_in };
    let vp = FsPath::new(&vpath);
    let dir = match vp.parent() {
        Some(d) => d.to_path_buf(),
        None => return err_json(StatusCode::BAD_REQUEST, "视频路径异常"),
    };
    let stem = vp.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let fname_out = format!("{stem}.{lang}.{ext}");
    let dest = dir.join(&fname_out);
    if dest.exists() {
        return err_json(
            StatusCode::CONFLICT,
            &format!("相同语言的字幕文件已存在（{fname_out}），请先删除现有字幕或更换语言"),
        );
    }
    if let Err(e) = tokio::fs::write(&dest, &data).await {
        return err_json(StatusCode::INTERNAL_SERVER_ERROR, &format!("保存字幕失败：{e}"));
    }
    let dest_s = dest.to_string_lossy().to_string();
    let subs = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        refresh_subtitles_for(&db, &id, &vpath);
        let _ = db.execute(
            "UPDATE subtitles SET label=?3 WHERE video_id=?1 AND path=?2",
            params![id, dest_s, label],
        );
        list_subs_json(&db, &id)
    };
    audit_log(
        &st,
        &ci.0,
        "admin",
        "admin",
        "上传字幕",
        &vtitle,
        &format!("{lang} · {fname_out}（{}）· {id}", fmt_bytes(data.len() as i64)),
    );
    Json(json!({"ok": true, "subtitles": subs})).into_response()
}

async fn admin_video_subtitle_delete(
    State(st): State<AppState>,
    Extension(ci): Extension<ClientIp>,
    Path((id, idx)): Path<(String, i64)>,
) -> Response {
    let vinfo: Option<(String, String)> = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        db.query_row("SELECT path, title FROM videos WHERE id=?1", params![id], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .ok()
    };
    let (vpath, vtitle) = match vinfo {
        Some(x) => x,
        None => return err_json(StatusCode::NOT_FOUND, "视频不存在"),
    };
    if vpath.starts_with("s3://") {
        return err_json(StatusCode::BAD_REQUEST, "对象存储视频不支持管理外挂字幕");
    }
    let sub: Option<(String, String, String)> = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        db.query_row(
            "SELECT path, label, lang FROM subtitles WHERE video_id=?1 AND idx=?2",
            params![id, idx],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .ok()
    };
    let (spath, label, lang) = match sub {
        Some(x) => x,
        None => return err_json(StatusCode::NOT_FOUND, "字幕不存在"),
    };
    let sp = FsPath::new(&spath);
    let vp = FsPath::new(&vpath);
    let stem = vp.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let okname = sp
        .file_name()
        .map(|n| {
            let n = n.to_string_lossy().to_string();
            n.starts_with(&format!("{stem}."))
                && SUB_EXTS.contains(&n.rsplit('.').next().unwrap_or("").to_lowercase().as_str())
        })
        .unwrap_or(false);
    if sp.parent() != vp.parent() || !okname {
        return err_json(StatusCode::BAD_REQUEST, "仅支持删除与视频同目录的外挂字幕文件");
    }
    let _ = fs::remove_file(sp);
    let subs = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        refresh_subtitles_for(&db, &id, &vpath);
        list_subs_json(&db, &id)
    };
    audit_log(
        &st,
        &ci.0,
        "admin",
        "admin",
        "删除字幕",
        &vtitle,
        &format!("{lang} · {label} · {}（idx {idx}）", spath),
    );
    Json(json!({"ok": true, "subtitles": subs})).into_response()
}

// ───────────────────────────── 进度条悬停预览帧（按秒缓存） ─────────────────────────────

fn make_preview_frame(ffmpeg: &str, src: &FsPath, out: &FsPath, at: f64, dur: Option<f64>) -> bool {
    let at = match dur {
        Some(d) if d > 0.0 => at.min((d - 0.05).max(0.0)),
        _ => at,
    };
    let ok = std::process::Command::new(ffmpeg)
        .args(["-y", "-v", "error", "-ss", &format!("{at:.2}"), "-i"])
        .arg(src)
        .args(["-frames:v", "1", "-vf", "scale=320:-2:flags=bicubic", "-q:v", "5"])
        .arg(out)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    ok && out.is_file()
}

// ───────────────────────────── 评论与弹幕（视频详情页评论 + 播放器弹幕覆盖层） ─────────────────────────────

fn video_title_gid(st: &AppState, id: &str) -> Option<(String, Option<i64>)> {
    let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
    db.query_row("SELECT title, group_id FROM videos WHERE id=?1", params![id], |r| {
        Ok((r.get(0)?, r.get(1)?))
    })
    .ok()
}

/// 当前账号的展示身份：管理员以 uid=0 记录（与收藏一致）
fn actor_display(actor: &Actor) -> (i64, String) {
    match actor {
        Actor::Admin => (0, "管理员".to_string()),
        Actor::User { id, username } => (*id, username.clone()),
    }
}

async fn api_comments_list(
    State(st): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
) -> Response {
    let (_title, gid) = match video_title_gid(&st, &id) {
        Some(x) => x,
        None => return err_json(StatusCode::NOT_FOUND, "视频不存在"),
    };
    if !can_view_video(&st, &actor, gid) {
        return err_json(StatusCode::NOT_FOUND, "视频不存在");
    }
    let (uid, _) = actor_display(&actor);
    let admin = actor.is_admin();
    let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
    let mut items: Vec<Value> = Vec::new();
    if let Ok(mut stmt) = db.prepare(
        "SELECT id, user_id, username, content, created_at FROM comments WHERE video_id=?1 ORDER BY id DESC LIMIT 500",
    ) {
        if let Ok(iter) = stmt.query_map(params![id], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, Option<i64>>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, i64>(4)?,
            ))
        }) {
            for (cid, cuid, uname, content, created) in iter.flatten() {
                let mine = cuid == Some(uid) && !admin;
                let owner = cuid == Some(uid);
                items.push(json!({
                    "id": cid, "username": uname, "content": content, "created_at": created,
                    "mine": mine, "can_delete": admin || owner
                }));
            }
        }
    }
    Json(json!({"items": items, "total": items.len()})).into_response()
}

#[derive(Deserialize)]
struct CommentBody {
    #[serde(default)]
    content: String,
}

async fn api_comment_create(
    State(st): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
    Json(b): Json<CommentBody>,
) -> Response {
    let (title, gid) = match video_title_gid(&st, &id) {
        Some(x) => x,
        None => return err_json(StatusCode::NOT_FOUND, "视频不存在"),
    };
    if !can_view_video(&st, &actor, gid) {
        return err_json(StatusCode::NOT_FOUND, "视频不存在");
    }
    let content = b.content.trim().to_string();
    if content.is_empty() || char_len(&content) > 500 {
        return err_json(StatusCode::BAD_REQUEST, "评论内容需为 1–500 字");
    }
    let (uid, uname) = actor_display(&actor);
    let now = now_secs();
    let cid = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let _ = db.execute(
            "INSERT INTO comments(video_id, user_id, username, content, created_at) VALUES(?1,?2,?3,?4,?5)",
            params![id, uid, uname, content, now],
        );
        db.last_insert_rowid()
    };
    let _ = title;
    Json(json!({
        "ok": true,
        "item": {"id": cid, "username": uname, "content": content, "created_at": now, "mine": true, "can_delete": true}
    }))
    .into_response()
}

async fn api_comment_delete(
    State(st): State<AppState>,
    Extension(actor): Extension<Actor>,
    Extension(ci): Extension<ClientIp>,
    Path((id, cid)): Path<(String, i64)>,
) -> Response {
    let (vtitle, gid) = match video_title_gid(&st, &id) {
        Some(x) => x,
        None => return err_json(StatusCode::NOT_FOUND, "视频不存在"),
    };
    if !can_view_video(&st, &actor, gid) {
        return err_json(StatusCode::NOT_FOUND, "视频不存在");
    }
    let row: Option<(Option<i64>, String)> = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        db.query_row(
            "SELECT user_id, username FROM comments WHERE id=?1 AND video_id=?2",
            params![cid, id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .ok()
    };
    let (owner, uname) = match row {
        Some(x) => x,
        None => return err_json(StatusCode::NOT_FOUND, "评论不存在"),
    };
    let (uid, myname) = actor_display(&actor);
    if !actor.is_admin() && owner != Some(uid) {
        return err_json(StatusCode::FORBIDDEN, "只能删除自己的评论");
    }
    {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let _ = db.execute("DELETE FROM comments WHERE id=?1", params![cid]);
    }
    audit_log(
        &st,
        &ci.0,
        &myname,
        if actor.is_admin() { "admin" } else { "user" },
        "删除评论",
        &vtitle,
        &format!("评论 #{cid}（作者 {uname}）· {id}"),
    );
    Json(json!({"ok": true})).into_response()
}

async fn api_danmaku_list(
    State(st): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
) -> Response {
    let (_title, gid) = match video_title_gid(&st, &id) {
        Some(x) => x,
        None => return err_json(StatusCode::NOT_FOUND, "视频不存在"),
    };
    if !can_view_video(&st, &actor, gid) {
        return err_json(StatusCode::NOT_FOUND, "视频不存在");
    }
    let (uid, _) = actor_display(&actor);
    let admin = actor.is_admin();
    let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
    let mut items: Vec<Value> = Vec::new();
    if let Ok(mut stmt) = db.prepare(
        "SELECT id, user_id, username, ts, text, created_at FROM danmaku WHERE video_id=?1 ORDER BY ts, id LIMIT 2000",
    ) {
        if let Ok(iter) = stmt.query_map(params![id], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, Option<i64>>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, f64>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, i64>(5)?,
            ))
        }) {
            for (did, duid, uname, ts, text, created) in iter.flatten() {
                let mine = duid == Some(uid) && !admin;
                let owner = duid == Some(uid);
                items.push(json!({
                    "id": did, "username": uname, "ts": ts, "text": text, "created_at": created,
                    "mine": mine, "can_delete": admin || owner
                }));
            }
        }
    }
    Json(json!({"items": items, "total": items.len()})).into_response()
}

#[derive(Deserialize)]
struct DanmakuBody {
    #[serde(default)]
    ts: f64,
    #[serde(default)]
    text: String,
}

async fn api_danmaku_create(
    State(st): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
    Json(b): Json<DanmakuBody>,
) -> Response {
    let (title, gid) = match video_title_gid(&st, &id) {
        Some(x) => x,
        None => return err_json(StatusCode::NOT_FOUND, "视频不存在"),
    };
    if !can_view_video(&st, &actor, gid) {
        return err_json(StatusCode::NOT_FOUND, "视频不存在");
    }
    let text = b.text.trim().to_string();
    if text.is_empty() || char_len(&text) > 80 {
        return err_json(StatusCode::BAD_REQUEST, "弹幕内容需为 1–80 字");
    }
    if !b.ts.is_finite() || b.ts < 0.0 {
        return err_json(StatusCode::BAD_REQUEST, "弹幕时间点无效");
    }
    let ts = b.ts.min(86400.0);
    let (uid, uname) = actor_display(&actor);
    let now = now_secs();
    let did = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let _ = db.execute(
            "INSERT INTO danmaku(video_id, user_id, username, ts, text, created_at) VALUES(?1,?2,?3,?4,?5,?6)",
            params![id, uid, uname, ts, text, now],
        );
        db.last_insert_rowid()
    };
    let _ = title;
    Json(json!({
        "ok": true,
        "item": {"id": did, "username": uname, "ts": ts, "text": text, "created_at": now, "mine": true, "can_delete": true}
    }))
    .into_response()
}

async fn api_danmaku_delete(
    State(st): State<AppState>,
    Extension(actor): Extension<Actor>,
    Extension(ci): Extension<ClientIp>,
    Path((id, did)): Path<(String, i64)>,
) -> Response {
    let (vtitle, gid) = match video_title_gid(&st, &id) {
        Some(x) => x,
        None => return err_json(StatusCode::NOT_FOUND, "视频不存在"),
    };
    if !can_view_video(&st, &actor, gid) {
        return err_json(StatusCode::NOT_FOUND, "视频不存在");
    }
    let row: Option<(Option<i64>, String)> = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        db.query_row(
            "SELECT user_id, username FROM danmaku WHERE id=?1 AND video_id=?2",
            params![did, id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .ok()
    };
    let (owner, uname) = match row {
        Some(x) => x,
        None => return err_json(StatusCode::NOT_FOUND, "弹幕不存在"),
    };
    let (uid, myname) = actor_display(&actor);
    if !actor.is_admin() && owner != Some(uid) {
        return err_json(StatusCode::FORBIDDEN, "只能删除自己的弹幕");
    }
    {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let _ = db.execute("DELETE FROM danmaku WHERE id=?1", params![did]);
    }
    audit_log(
        &st,
        &ci.0,
        &myname,
        if actor.is_admin() { "admin" } else { "user" },
        "删除弹幕",
        &vtitle,
        &format!("弹幕 #{did}（作者 {uname}）· {id}"),
    );
    Json(json!({"ok": true})).into_response()
}

// ───────────────────────────── 播放带宽限速（全局令牌桶，KB/s） ─────────────────────────────

fn rate_limit_kbps(st: &AppState) -> i64 {
    let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
    setting_get(&db, "stream_rate_limit_kbps")
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(0)
        .clamp(0, 1_048_576)
}

fn playback_info(st: &AppState) -> Value {
    json!({ "rate_limit_kbps": rate_limit_kbps(st) })
}

async fn admin_playback_get(State(st): State<AppState>) -> Json<Value> {
    Json(playback_info(&st))
}

#[derive(Deserialize)]
struct PlaybackBody {
    rate_limit_kbps: i64,
}

async fn admin_playback_put(
    State(st): State<AppState>,
    Extension(ci): Extension<ClientIp>,
    Json(b): Json<PlaybackBody>,
) -> Response {
    if !(0..=1_048_576).contains(&b.rate_limit_kbps) {
        return err_json(StatusCode::BAD_REQUEST, "带宽上限需为 0–1048576 KB/s（0 表示不限速）");
    }
    {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let _ = setting_set(&db, "stream_rate_limit_kbps", &b.rate_limit_kbps.to_string());
    }
    audit_log(
        &st,
        &ci.0,
        "admin",
        "admin",
        "修改播放限制",
        "",
        &if b.rate_limit_kbps == 0 {
            "带宽限速：关闭（不限速）".to_string()
        } else {
            format!("带宽上限：{} KB/s（全局共享，作用于登录播放与分享播放）", b.rate_limit_kbps)
        },
    );
    Json(json!({ "ok": true, "playback": playback_info(&st) })).into_response()
}

/// 等待令牌桶额度（最多睡 800ms 后重试）；kbps ≤ 0 直接放行
async fn rate_acquire(st: &AppState, bytes: usize, kbps: i64) {
    if kbps <= 0 || bytes == 0 {
        return;
    }
    let rate = kbps as f64 * 1024.0;
    let burst = (rate * 0.5).max(64.0 * 1024.0);
    for _ in 0..600 {
        let wait_ms = {
            let mut b = st.rate.lock().unwrap_or_else(|p| p.into_inner());
            let now_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0);
            if b.last_ms == 0 {
                b.tokens = burst;
                b.last_ms = now_ms;
            }
            let elapsed = (now_ms - b.last_ms).max(0) as f64 / 1000.0;
            b.tokens = (b.tokens + elapsed * rate).min(burst);
            b.last_ms = now_ms;
            if b.tokens >= bytes as f64 {
                b.tokens -= bytes as f64;
                0i64
            } else {
                (((bytes as f64 - b.tokens) / rate * 1000.0).ceil() as i64).clamp(10, 800)
            }
        };
        if wait_ms <= 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(wait_ms as u64)).await;
    }
}

/// 限速流：每 64KB 读取前向全局令牌桶申请额度（kbps>0 时使用）
fn throttled_body(st: AppState, file: tokio::fs::File, remaining: u64, kbps: i64) -> Body {
    use futures_util::stream;
    let s = stream::unfold((file, remaining), move |(mut file, rem)| {
        let st = st.clone();
        async move {
            if rem == 0 {
                return None;
            }
            let n = (rem as usize).min(64 * 1024);
            rate_acquire(&st, n, kbps).await;
            let mut buf = vec![0u8; n];
            match file.read(&mut buf).await {
                Ok(0) => None,
                Ok(k) => {
                    buf.truncate(k);
                    Some((Ok::<Vec<u8>, std::io::Error>(buf), (file, rem - k as u64)))
                }
                Err(e) => Some((Err(e), (file, 0))),
            }
        }
    });
    Body::from_stream(s)
}

// ───────────────────────────── PWA（manifest / service worker / 图标） ─────────────────────────────

const PWA_ICON_192: &[u8] = include_bytes!("../assets/icons/icon-192.png");
const PWA_ICON_512: &[u8] = include_bytes!("../assets/icons/icon-512.png");

const PWA_SW_JS: &str = r#"/* VideoHub service worker：仅缓存应用壳（首页/清单/图标），API、视频流与分享页始终走网络 */
const CACHE = 'videohub-shell-v1';
const PRECACHE = ['/', '/manifest.webmanifest', '/icons/icon-192.png', '/icons/icon-512.png'];
self.addEventListener('install', e => {
  e.waitUntil(caches.open(CACHE).then(c => c.addAll(PRECACHE)).then(() => self.skipWaiting()));
});
self.addEventListener('activate', e => {
  e.waitUntil(caches.keys().then(ks => Promise.all(ks.filter(k => k !== CACHE).map(k => caches.delete(k)))).then(() => self.clients.claim()));
});
self.addEventListener('fetch', e => {
  const req = e.request;
  if (req.method !== 'GET') return;
  const url = new URL(req.url);
  if (url.origin !== location.origin) return;
  if (url.pathname.startsWith('/api/') || url.pathname.startsWith('/s/')) return;
  if (req.mode === 'navigate') {
    e.respondWith(fetch(req).then(r => { const cp = r.clone(); caches.open(CACHE).then(c => c.put('/', cp)); return r; }).catch(() => caches.match('/')));
    return;
  }
  if (url.pathname.startsWith('/icons/') || url.pathname === '/manifest.webmanifest') {
    e.respondWith(caches.match(req).then(r => r || fetch(req)));
  }
});
"#;

async fn pwa_manifest(State(st): State<AppState>) -> Response {
    let name = current_site_name(&st);
    let short: String = if name.chars().count() > 8 {
        "VideoHub".to_string()
    } else {
        name.clone()
    };
    let v = json!({
        "name": name, "short_name": short, "description": "局域网视频库 - 在线播放",
        "start_url": "/", "scope": "/", "display": "standalone", "orientation": "any",
        "background_color": "#0a0e13", "theme_color": "#0a0e13", "lang": "zh-CN",
        "icons": [
            {"src": "/icons/icon-192.png", "sizes": "192x192", "type": "image/png", "purpose": "any"},
            {"src": "/icons/icon-512.png", "sizes": "512x512", "type": "image/png", "purpose": "any"}
        ]
    });
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/manifest+json; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-cache")
        .header("X-Content-Type-Options", "nosniff")
        .body(Body::from(v.to_string()))
        .unwrap()
}

async fn pwa_sw() -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/javascript; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-cache")
        .header("X-Content-Type-Options", "nosniff")
        .body(Body::from(PWA_SW_JS))
        .unwrap()
}

fn pwa_icon_response(bytes: &'static [u8]) -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "image/png")
        .header(header::CACHE_CONTROL, "public, max-age=86400")
        .body(Body::from(bytes.to_vec()))
        .unwrap()
}

async fn pwa_icon_192() -> Response {
    pwa_icon_response(PWA_ICON_192)
}

async fn pwa_icon_512() -> Response {
    pwa_icon_response(PWA_ICON_512)
}

// ───────────────────────────── LDAP 目录登录（简单绑定，按 DN 模板；无新增依赖，极简 BER） ─────────────────────────────

#[derive(Clone)]
struct LdapCfg {
    enabled: bool,
    server: String,
    base: String,
    dn_template: String,
}

fn ldap_cfg_from_db(db: &Connection) -> LdapCfg {
    let mut tpl = setting_get(db, "ldap_dn_template").unwrap_or_default();
    if tpl.trim().is_empty() {
        tpl = "uid={username},{base}".to_string();
    }
    LdapCfg {
        enabled: setting_get(db, "ldap_enabled").map(|v| v == "1").unwrap_or(false),
        server: setting_get(db, "ldap_server").unwrap_or_default(),
        base: setting_get(db, "ldap_base").unwrap_or_default(),
        dn_template: tpl,
    }
}

fn ldap_cfg_json(c: &LdapCfg) -> Value {
    json!({ "enabled": c.enabled, "server": c.server, "base": c.base, "dn_template": c.dn_template })
}

fn ldap_bind_dn(tpl: &str, base: &str, username: &str) -> String {
    // 用户名中的危险字符做 DN 转义（RFC 4514 常见字符）
    let esc: String = username
        .chars()
        .flat_map(|c| {
            if matches!(c, ',' | '+' | '"' | '\\' | '<' | '>' | ';' | '=') {
                vec!['\\', c]
            } else {
                vec![c]
            }
        })
        .collect();
    tpl.replace("{username}", &esc).replace("{base}", base)
}

fn ber_len_out(len: usize) -> Vec<u8> {
    if len < 128 {
        vec![len as u8]
    } else if len < 256 {
        vec![0x81, len as u8]
    } else {
        vec![0x82, (len >> 8) as u8, (len & 0xff) as u8]
    }
}

fn ber_tlv(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(body.len() + 4);
    v.push(tag);
    v.extend(ber_len_out(body.len()));
    v.extend_from_slice(body);
    v
}

/// 极简 BER TLV 读取：返回 (tag, value, rest)
fn ber_read(buf: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    if buf.len() < 2 {
        return None;
    }
    let tag = buf[0];
    let (len, hdr) = if buf[1] & 0x80 == 0 {
        (buf[1] as usize, 2)
    } else {
        let n = (buf[1] & 0x7f) as usize;
        if n == 0 || n > 4 || buf.len() < 2 + n {
            return None;
        }
        let mut l = 0usize;
        for i in 0..n {
            l = (l << 8) | buf[2 + i] as usize;
        }
        (l, 2 + n)
    };
    if buf.len() < hdr + len {
        return None;
    }
    Some((tag, &buf[hdr..hdr + len], &buf[hdr + len..]))
}

fn ldap_bind_request(dn: &str, password: &str) -> Vec<u8> {
    let mut bind = Vec::new();
    bind.extend(ber_tlv(0x02, &[3])); // version 3
    bind.extend(ber_tlv(0x04, dn.as_bytes()));
    bind.extend(ber_tlv(0x80, password.as_bytes())); // context [0] simple
    let mut msg = Vec::new();
    msg.extend(ber_tlv(0x02, &[1])); // messageID 1
    msg.extend(ber_tlv(0x60, &bind)); // [APPLICATION 0] BindRequest
    ber_tlv(0x30, &msg)
}

/// 解析 BindResponse（0x61）中的 resultCode（0=成功，49=invalidCredentials）
fn ldap_parse_bind_result(buf: &[u8]) -> Option<u32> {
    let (tag, body, _) = ber_read(buf)?;
    if tag != 0x30 {
        return None;
    }
    let (_t, _mid, rest) = ber_read(body)?;
    let (op_tag, op, _) = ber_read(rest)?;
    if op_tag != 0x61 {
        return None;
    }
    let (rt, rv, _) = ber_read(op)?;
    if rt != 0x0a || rv.is_empty() {
        return None;
    }
    Some(*rv.last().unwrap_or(&0xff) as u32)
}

fn ldap_bind(cfg: &LdapCfg, username: &str, password: &str) -> Result<(), String> {
    use std::io::{Read, Write};
    use std::net::ToSocketAddrs;
    if cfg.server.is_empty() {
        return Err("LDAP 服务器未配置".into());
    }
    let dn = ldap_bind_dn(&cfg.dn_template, &cfg.base, username);
    let req = ldap_bind_request(&dn, password);
    let mut addrs = cfg
        .server
        .to_socket_addrs()
        .map_err(|e| format!("LDAP 地址解析失败：{e}"))?;
    let sock = addrs.next().ok_or_else(|| "LDAP 地址解析失败".to_string())?;
    let mut stream = std::net::TcpStream::connect_timeout(&sock, Duration::from_secs(5))
        .map_err(|e| format!("连接 LDAP 失败：{e}"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    stream.write_all(&req).map_err(|e| format!("发送 LDAP 请求失败：{e}"))?;
    let mut buf = vec![0u8; 4096];
    let n = stream.read(&mut buf).map_err(|e| format!("读取 LDAP 响应失败：{e}"))?;
    if n == 0 {
        return Err("LDAP 无响应".into());
    }
    match ldap_parse_bind_result(&buf[..n]) {
        Some(0) => Ok(()),
        Some(49) => Err("LDAP 认证失败（用户名或密码错误）".into()),
        Some(code) => Err(format!("LDAP 绑定失败（resultCode={code}）")),
        None => Err("LDAP 响应无法解析".into()),
    }
}

async fn ldap_login_attempt(st: &AppState, username: &str, password: &str) -> bool {
    let cfg = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        ldap_cfg_from_db(&db)
    };
    if !cfg.enabled || cfg.server.is_empty() || password.is_empty() {
        return false;
    }
    let u = username.to_string();
    let p = password.to_string();
    tokio::task::spawn_blocking(move || ldap_bind(&cfg, &u, &p).is_ok())
        .await
        .unwrap_or(false)
}

/// LDAP 登录成功但本地无账号时自动建号（本地密码为随机不可猜值；授权仍需管理员分配）
fn ensure_ldap_user(st: &AppState, username: &str) -> Result<i64, String> {
    let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
    if let Ok(uid) = db.query_row("SELECT id FROM users WHERE username=?1", params![username], |r| r.get::<_, i64>(0)) {
        return Ok(uid);
    }
    let rand_pw = random_token();
    let hash = hash_password(&rand_pw).ok_or_else(|| "创建 LDAP 账号失败".to_string())?;
    let now = now_secs();
    db.execute(
        "INSERT INTO users(username, pass_hash, created_at, pass_changed_at) VALUES(?1,?2,?3,?3)",
        params![username, hash, now],
    )
    .map_err(|e| format!("创建 LDAP 账号失败：{e}"))?;
    Ok(db.last_insert_rowid())
}

async fn admin_ldap_get(State(st): State<AppState>) -> Json<Value> {
    let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
    Json(ldap_cfg_json(&ldap_cfg_from_db(&db)))
}

#[derive(Deserialize)]
struct LdapBody {
    enabled: bool,
    #[serde(default)]
    server: String,
    #[serde(default)]
    base: String,
    #[serde(default)]
    dn_template: String,
}

async fn admin_ldap_put(
    State(st): State<AppState>,
    Extension(ci): Extension<ClientIp>,
    Json(b): Json<LdapBody>,
) -> Response {
    let server = b.server.trim().to_string();
    let base = b.base.trim().to_string();
    let mut tpl = b.dn_template.trim().to_string();
    if tpl.is_empty() {
        tpl = "uid={username},{base}".to_string();
    }
    if b.enabled {
        if server.is_empty() || !server.contains(':') || server.chars().any(|c| c.is_whitespace()) {
            return err_json(StatusCode::BAD_REQUEST, "LDAP 服务器需为 host:port（如 10.0.0.5:389）");
        }
        if base.is_empty() {
            return err_json(StatusCode::BAD_REQUEST, "启用 LDAP 需填写 Base DN（如 dc=example,dc=com）");
        }
        if !tpl.contains("{username}") || tpl.len() > 300 {
            return err_json(StatusCode::BAD_REQUEST, "DN 模板必须包含 {username}（可用 {base}），且不超过 300 字符");
        }
    }
    let cfg = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let _ = setting_set(&db, "ldap_enabled", if b.enabled { "1" } else { "0" });
        let _ = setting_set(&db, "ldap_server", &server);
        let _ = setting_set(&db, "ldap_base", &base);
        let _ = setting_set(&db, "ldap_dn_template", &tpl);
        ldap_cfg_from_db(&db)
    };
    audit_log(
        &st,
        &ci.0,
        "admin",
        "admin",
        "修改LDAP设置",
        "",
        &format!(
            "{} · 服务器 {} · Base {} · 模板 {}",
            if b.enabled { "启用" } else { "关闭" },
            if server.is_empty() { "无".into() } else { server.clone() },
            if base.is_empty() { "无".into() } else { base.clone() },
            tpl
        ),
    );
    Json(json!({ "ok": true, "ldap": ldap_cfg_json(&cfg) })).into_response()
}

#[derive(Deserialize)]
struct LdapTestBody {
    #[serde(default)]
    username: Option<String>,
    #[serde(default)]
    password: Option<String>,
}

/// 测试 LDAP：提供 username+password 时实际执行一次绑定，否则只测 TCP 连通性
async fn admin_ldap_test(
    State(st): State<AppState>,
    Extension(ci): Extension<ClientIp>,
    Json(b): Json<LdapTestBody>,
) -> Response {
    let cfg = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        ldap_cfg_from_db(&db)
    };
    if cfg.server.is_empty() {
        return err_json(StatusCode::BAD_REQUEST, "请先保存 LDAP 服务器地址");
    }
    let user = b.username.unwrap_or_default().trim().to_string();
    let pass = b.password.unwrap_or_default();
    let res = tokio::task::spawn_blocking(move || -> Result<String, String> {
        if !user.is_empty() || !pass.is_empty() {
            match ldap_bind(&cfg, &user, &pass) {
                Ok(()) => Ok(format!("绑定成功（{}）", ldap_bind_dn(&cfg.dn_template, &cfg.base, &user))),
                Err(e) => Err(e),
            }
        } else {
            use std::net::ToSocketAddrs;
            let mut addrs = cfg.server.to_socket_addrs().map_err(|e| format!("地址解析失败：{e}"))?;
            let sock = addrs.next().ok_or_else(|| "地址解析失败".to_string())?;
            std::net::TcpStream::connect_timeout(&sock, Duration::from_secs(5))
                .map(|_| format!("TCP 连接成功（{}）", cfg.server))
                .map_err(|e| format!("TCP 连接失败：{e}"))
        }
    })
    .await
    .unwrap_or_else(|e| Err(e.to_string()));
    match res {
        Ok(msg) => {
            audit_log(&st, &ci.0, "admin", "admin", "测试LDAP连接", "成功", &msg);
            Json(json!({ "ok": true, "message": msg })).into_response()
        }
        Err(e) => {
            audit_log(&st, &ci.0, "admin", "admin", "测试LDAP连接", "失败", &e.chars().take(200).collect::<String>());
            Json(json!({ "ok": false, "message": e })).into_response()
        }
    }
}

// ───────────────────────────── 分享链接（免登录播放：有效期 / 访问密码 / 下载开关 / 可撤销） ─────────────────────────────

/// 纯 Rust SHA-256（用于从 分享密钥+令牌+密码哈希 派生无状态访问凭据 k，重启后仍有效）
fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];
    let mut msg = data.to_vec();
    let bit_len = (data.len() as u64) * 8;
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in msg.chunks(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([chunk[i * 4], chunk[i * 4 + 1], chunk[i * 4 + 2], chunk[i * 4 + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let (mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh) =
            (h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7]);
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }
    h.iter().map(|x| format!("{x:08x}")).collect::<Vec<_>>().join("")
}

#[derive(Clone)]
struct ShareRow {
    id: String,
    video_id: String,
    title: String,
    created_by: String,
    created_at: i64,
    expires_at: i64,
    password_hash: String,
    allow_download: bool,
    revoked: bool,
    views: i64,
    last_view_at: i64,
}

impl ShareRow {
    fn status(&self) -> &'static str {
        if self.revoked {
            "revoked"
        } else if self.expires_at > 0 && now_secs() > self.expires_at {
            "expired"
        } else {
            "active"
        }
    }
    fn usable(&self) -> Result<(), &'static str> {
        match self.status() {
            "revoked" => Err("分享链接已被撤销"),
            "expired" => Err("分享链接已过期"),
            _ => Ok(()),
        }
    }
}

fn share_json(s: &ShareRow) -> Value {
    json!({
        "id": s.id, "video_id": s.video_id, "title": s.title, "created_by": s.created_by,
        "created_at": s.created_at, "expires_at": s.expires_at,
        "has_password": !s.password_hash.is_empty(), "allow_download": s.allow_download,
        "revoked": s.revoked, "status": s.status(), "views": s.views, "last_view_at": s.last_view_at,
        "url": format!("/s/{}", s.id)
    })
}

fn share_by_id(db: &Connection, id: &str) -> Option<ShareRow> {
    db.query_row(
        "SELECT id, video_id, title, created_by, created_at, expires_at, password_hash, allow_download, revoked, views, last_view_at
         FROM shares WHERE id=?1",
        params![id],
        |r| {
            Ok(ShareRow {
                id: r.get(0)?,
                video_id: r.get(1)?,
                title: r.get(2)?,
                created_by: r.get(3)?,
                created_at: r.get(4)?,
                expires_at: r.get(5)?,
                password_hash: r.get(6)?,
                allow_download: r.get::<_, i64>(7)? != 0,
                revoked: r.get::<_, i64>(8)? != 0,
                views: r.get(9)?,
                last_view_at: r.get(10)?,
            })
        },
    )
    .ok()
}

/// 分享访问凭据 k = SHA-256(share_secret : 分享 id : 密码哈希)（无状态，重启不失效）
fn share_key(db: &Connection, id: &str, password_hash: &str) -> String {
    let secret = match setting_get(db, "share_secret") {
        Some(s) if s.len() >= 32 => s,
        _ => {
            let s = random_token();
            let _ = setting_set(db, "share_secret", &s);
            s
        }
    };
    sha256_hex(format!("{secret}:{id}:{password_hash}").as_bytes())
}

/// 有密码的分享要求 k 匹配；无密码分享直接放行
fn share_check_key(db: &Connection, s: &ShareRow, k: &str) -> Result<(), &'static str> {
    if s.password_hash.is_empty() {
        return Ok(());
    }
    let want = share_key(db, &s.id, &s.password_hash);
    if !k.is_empty() && k == want {
        Ok(())
    } else {
        Err("需要访问密码")
    }
}

fn share_lookup(db: &Connection, id: &str, k: &str) -> Result<(ShareRow, String, String, String, String), Response> {
    let s = match share_by_id(db, id) {
        Some(s) => s,
        None => return Err(err_json(StatusCode::NOT_FOUND, "分享链接不存在")),
    };
    if let Err(e) = s.usable() {
        return Err(err_json(StatusCode::GONE, e));
    }
    if let Err(e) = share_check_key(db, &s, k) {
        return Err(err_json(StatusCode::FORBIDDEN, e));
    }
    let v: Option<(String, String, String, String)> = db
        .query_row(
            "SELECT path, rel, ext, title FROM videos WHERE id=?1",
            params![s.video_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .ok();
    match v {
        Some((path, rel, ext, title)) => Ok((s, path, rel, ext, title)),
        None => Err(err_json(StatusCode::NOT_FOUND, "视频不存在或已删除")),
    }
}

#[derive(Deserialize)]
struct ShareCreateBody {
    #[serde(default)]
    expires_days: Option<i64>,
    #[serde(default)]
    password: Option<String>,
    #[serde(default)]
    allow_download: Option<bool>,
}

/// 为视频创建分享链接（管理员）：expires_days 0=永久、1–365 天；password 可为空（≥4 字符）；allow_download 默认不允许
async fn admin_video_share_create(
    State(st): State<AppState>,
    Extension(ci): Extension<ClientIp>,
    Path(vid): Path<String>,
    Json(b): Json<ShareCreateBody>,
) -> Response {
    let expires_days = b.expires_days.unwrap_or(0);
    if !(0..=365).contains(&expires_days) {
        return err_json(StatusCode::BAD_REQUEST, "有效期天数需为 0–365（0 表示永久）");
    }
    let pwd = b.password.unwrap_or_default().trim().to_string();
    if char_len(&pwd) > 64 {
        return err_json(StatusCode::BAD_REQUEST, "访问密码最多 64 个字符");
    }
    if !pwd.is_empty() && char_len(&pwd) < 4 {
        return err_json(StatusCode::BAD_REQUEST, "访问密码至少 4 个字符（留空表示无需密码）");
    }
    let (title, path): (String, String) = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        match db.query_row("SELECT title, path FROM videos WHERE id=?1", params![vid], |r| {
            Ok((r.get(0)?, r.get(1)?))
        }) {
            Ok(x) => x,
            Err(_) => return err_json(StatusCode::NOT_FOUND, "视频不存在"),
        }
    };
    if path.starts_with("s3://") {
        return err_json(StatusCode::BAD_REQUEST, "对象存储视频暂不支持分享链接，请直接授权账号或先生成本地副本");
    }
    let pwd_hash = if pwd.is_empty() {
        String::new()
    } else {
        let pw = pwd.clone();
        match tokio::task::spawn_blocking(move || hash_password(&pw)).await {
            Ok(Some(h)) => h,
            _ => return err_json(StatusCode::INTERNAL_SERVER_ERROR, "密码哈希失败"),
        }
    };
    let allow = b.allow_download.unwrap_or(false);
    let id: String = random_token().chars().take(24).collect();
    let now = now_secs();
    let expires_at = if expires_days > 0 { now + expires_days * 86400 } else { 0 };
    let s = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let _ = db.execute(
            "INSERT INTO shares(id, video_id, title, created_by, created_at, expires_at, password_hash, allow_download) VALUES(?1,?2,?3,'admin',?4,?5,?6,?7)",
            params![id, vid, title, now, expires_at, pwd_hash, if allow { 1i64 } else { 0i64 }],
        );
        share_by_id(&db, &id)
    };
    let s = match s {
        Some(s) => s,
        None => return err_json(StatusCode::INTERNAL_SERVER_ERROR, "创建分享失败"),
    };
    audit_log(
        &st,
        &ci.0,
        "admin",
        "admin",
        "创建分享链接",
        &title,
        &format!(
            "{id} · 有效期 {} · 访问密码{} · 下载{}",
            if expires_days > 0 { format!("{expires_days} 天") } else { "永久".into() },
            if s.password_hash.is_empty() { "无" } else { "有" },
            if allow { "允许" } else { "不允许" }
        ),
    );
    Json(json!({"ok": true, "share": share_json(&s)})).into_response()
}

#[derive(Deserialize)]
struct SharesQuery {
    video_id: Option<String>,
}

async fn admin_shares_list(State(st): State<AppState>, Query(q): Query<SharesQuery>) -> Json<Value> {
    let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
    let mut items: Vec<Value> = Vec::new();
    if let Ok(mut stmt) = db.prepare(
        "SELECT id, video_id, title, created_by, created_at, expires_at, password_hash, allow_download, revoked, views, last_view_at
         FROM shares ORDER BY created_at DESC LIMIT 500",
    ) {
        if let Ok(iter) = stmt.query_map([], |r| {
            Ok(ShareRow {
                id: r.get(0)?,
                video_id: r.get(1)?,
                title: r.get(2)?,
                created_by: r.get(3)?,
                created_at: r.get(4)?,
                expires_at: r.get(5)?,
                password_hash: r.get(6)?,
                allow_download: r.get::<_, i64>(7)? != 0,
                revoked: r.get::<_, i64>(8)? != 0,
                views: r.get(9)?,
                last_view_at: r.get(10)?,
            })
        }) {
            for s in iter.flatten() {
                if let Some(vid) = q.video_id.as_deref().filter(|v| !v.is_empty()) {
                    if s.video_id != vid {
                        continue;
                    }
                }
                items.push(share_json(&s));
            }
        }
    }
    let active = items.iter().filter(|x| x["status"] == "active").count();
    Json(json!({"items": items, "active": active, "server_time": now_secs()}))
}

async fn admin_share_revoke(
    State(st): State<AppState>,
    Extension(ci): Extension<ClientIp>,
    Path(id): Path<String>,
) -> Response {
    let (title, changed) = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let s = share_by_id(&db, &id);
        let changed = db.execute("UPDATE shares SET revoked=1 WHERE id=?1", params![id]).unwrap_or(0);
        (s.map(|s| s.title).unwrap_or_default(), changed)
    };
    if changed == 0 {
        return err_json(StatusCode::NOT_FOUND, "分享链接不存在");
    }
    audit_log(&st, &ci.0, "admin", "admin", "撤销分享链接", &title, &format!("{id} 已失效"));
    Json(json!({"ok": true})).into_response()
}

/// 公开：分享信息（是否存在 / 是否需密码 / 是否允许下载 / 到期时间）
// 注意：先取站点名（内部会加锁 db），再持锁查询，避免同一把不可重入锁嵌套死锁
async fn api_share_info(State(st): State<AppState>, Path(id): Path<String>) -> Response {
    let site_name = current_site_name(&st);
    let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
    let s = match share_by_id(&db, &id) {
        Some(s) => s,
        None => return err_json(StatusCode::NOT_FOUND, "分享链接不存在"),
    };
    if let Err(e) = s.usable() {
        return err_json(StatusCode::GONE, e);
    }
    let exists: i64 = db
        .query_row("SELECT COUNT(*) FROM videos WHERE id=?1", params![s.video_id], |r| r.get(0))
        .unwrap_or(0);
    if exists == 0 {
        return err_json(StatusCode::NOT_FOUND, "视频不存在或已删除");
    }
    Json(json!({
        "ok": true, "title": s.title, "has_password": !s.password_hash.is_empty(),
        "allow_download": s.allow_download, "expires_at": s.expires_at, "created_at": s.created_at,
        "site_name": site_name
    }))
    .into_response()
}

#[derive(Deserialize)]
struct ShareAuthBody {
    #[serde(default)]
    password: String,
}

/// 公开：提交访问密码换取访问凭据 k（复用登录限速：同分享 5 次错误锁定，同 IP 20 次）
async fn api_share_auth(
    State(st): State<AppState>,
    Extension(ci): Extension<ClientIp>,
    Path(id): Path<String>,
    Json(b): Json<ShareAuthBody>,
) -> Response {
    let keys = vec![(format!("share|{}", id), 5usize), (format!("ip|{}", ci.0), 20usize)];
    if let Some(rem) = lg_blocked(&st, &keys) {
        return err_429(rem);
    }
    let s = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        match share_by_id(&db, &id) {
            Some(s) => s,
            None => return err_json(StatusCode::NOT_FOUND, "分享链接不存在"),
        }
    };
    if let Err(e) = s.usable() {
        return err_json(StatusCode::GONE, e);
    }
    if s.password_hash.is_empty() {
        return Json(json!({"ok": true, "key": ""})).into_response();
    }
    let pw = b.password.trim().to_string();
    let hash = s.password_hash.clone();
    let ok = tokio::task::spawn_blocking(move || verify_password(&pw, &hash))
        .await
        .unwrap_or(false);
    if !ok {
        let lock = lg_fail(&st, &keys);
        if lock > 0 {
            return err_429(lock);
        }
        return err_json(StatusCode::UNAUTHORIZED, "访问密码错误");
    }
    lg_clear(&st, &keys);
    let key = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        share_key(&db, &s.id, &s.password_hash)
    };
    Json(json!({"ok": true, "key": key})).into_response()
}

#[derive(Deserialize)]
struct ShareStreamQuery {
    #[serde(default)]
    k: String,
}

/// 公开：分享视频流（Range 取流；有密码的分享需 ?k=；从头取流时 views+1 并记「分享访问」审计）
async fn api_share_stream(
    State(st): State<AppState>,
    Extension(ci): Extension<ClientIp>,
    Path(id): Path<String>,
    Query(q): Query<ShareStreamQuery>,
    headers: HeaderMap,
) -> Response {
    let (s, path, rel, ext, _title) = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        match share_lookup(&db, &id, &q.k) {
            Ok(x) => x,
            Err(r) => return r,
        }
    };
    let mime = mime_for(&ext);
    let meta = match tokio::fs::metadata(&path).await {
        Ok(m) => m,
        Err(_) => return err_json(StatusCode::NOT_FOUND, "视频文件不存在或已移入回收站"),
    };
    let total = meta.len();
    if total == 0 {
        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, mime)
            .body(Body::empty())
            .unwrap();
    }
    let mut start = 0u64;
    let mut end = total - 1;
    let mut partial = false;
    if let Some(rh) = headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
    {
        match parse_range(&rh, total) {
            Some((st_, e)) => {
                start = st_;
                end = e;
                partial = true;
            }
            None => {
                return Response::builder()
                    .status(StatusCode::RANGE_NOT_SATISFIABLE)
                    .header(header::CONTENT_RANGE, format!("bytes */{total}"))
                    .body(Body::empty())
                    .unwrap();
            }
        }
    }
    if start == 0 {
        {
            let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
            let _ = db.execute(
                "UPDATE shares SET views = views + 1, last_view_at = ?2 WHERE id = ?1",
                params![id, now_secs()],
            );
        }
        let short: String = id.chars().take(6).collect();
        audit_log(&st, &ci.0, &format!("分享:{short}"), "share", "分享访问", &s.title, &format!("{id} · {rel}"));
    }
    let len = end - start + 1;
    let mut file = match tokio::fs::File::open(&path).await {
        Ok(f) => f,
        Err(_) => return err_json(StatusCode::NOT_FOUND, "无法打开文件"),
    };
    if start > 0 && file.seek(std::io::SeekFrom::Start(start)).await.is_err() {
        return err_json(StatusCode::INTERNAL_SERVER_ERROR, "seek 失败");
    }
    let kbps = rate_limit_kbps(&st);
    let body = if kbps > 0 {
        throttled_body(st.clone(), file, len, kbps)
    } else {
        Body::from_stream(ReaderStream::with_capacity(file.take(len), 128 * 1024))
    };
    let mut resp = Response::builder()
        .status(if partial { StatusCode::PARTIAL_CONTENT } else { StatusCode::OK })
        .header(header::CONTENT_TYPE, mime)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_LENGTH, len.to_string())
        .header(header::CACHE_CONTROL, "no-cache");
    if partial {
        resp = resp.header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{total}"));
    }
    resp.body(body).unwrap()
}

/// 公开：分享下载（仅 allow_download=true 的分享；有密码需 ?k=）
async fn api_share_download(
    State(st): State<AppState>,
    Extension(ci): Extension<ClientIp>,
    Path(id): Path<String>,
    Query(q): Query<ShareStreamQuery>,
) -> Response {
    let (s, path, rel, ext, title) = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        match share_lookup(&db, &id, &q.k) {
            Ok(x) => x,
            Err(r) => return r,
        }
    };
    if !s.allow_download {
        return err_json(StatusCode::FORBIDDEN, "该分享链接未允许下载");
    }
    let meta = match tokio::fs::metadata(&path).await {
        Ok(m) if m.is_file() => m,
        _ => return err_json(StatusCode::NOT_FOUND, "视频文件不存在或已移入回收站"),
    };
    let size = meta.len();
    let file = match tokio::fs::File::open(&path).await {
        Ok(f) => f,
        Err(_) => return err_json(StatusCode::NOT_FOUND, "无法打开视频文件"),
    };
    let fname = FsPath::new(&path)
        .file_name()
        .map(|x| x.to_string_lossy().to_string())
        .unwrap_or_else(|| format!("{title}.{}", if ext.is_empty() { "mp4" } else { &ext }));
    let ascii_fallback: String = title
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') { c } else { '_' })
        .collect();
    let fb = format!(
        "{}.{}",
        if ascii_fallback.trim_matches('_').is_empty() { "video" } else { &ascii_fallback },
        if ext.is_empty() { "mp4" } else { &ext }
    );
    let disp = format!(
        "attachment; filename=\"{}\"; filename*=UTF-8''{}",
        fb,
        pct_encode_filename(&fname)
    );
    let short: String = id.chars().take(6).collect();
    audit_log(&st, &ci.0, &format!("分享:{short}"), "share", "分享下载", &title, &format!("{id} · {rel}（{}）", fmt_bytes(size as i64)));
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, mime_for(&ext))
        .header(header::CONTENT_DISPOSITION, disp)
        .header(header::CONTENT_LENGTH, size.to_string())
        .header(header::CACHE_CONTROL, "no-store")
        .header("X-Content-Type-Options", "nosniff")
        .body(Body::from_stream(ReaderStream::with_capacity(file, 128 * 1024)))
        .unwrap()
}

const SHARE_PAGE_HTML: &str = r##"<!DOCTYPE html>
<html lang="zh-CN"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>分享视频</title>
<style>
[hidden]{display:none!important}
*{box-sizing:border-box}body{margin:0;background:#0b1017;color:#e8eef5;font:14px/1.6 -apple-system,"Segoe UI","Microsoft YaHei",sans-serif;min-height:100vh;display:flex;justify-content:center;padding:24px 14px}
.box{width:100%;max-width:980px}.brand{display:flex;align-items:center;gap:8px;color:#9db0c4;font-size:12px;margin-bottom:10px}
h1{font-size:19px;margin:0 0 4px;font-weight:600}.sub{color:#7f92a6;font-size:12px;margin-bottom:14px}
video{width:100%;max-height:74vh;background:#000;border-radius:10px;display:block;outline:none}
.pw{margin:16px 0;padding:16px;border:1px solid #23303f;border-radius:10px;background:#111a24;max-width:420px}
.pw input{width:100%;height:38px;margin:8px 0 10px;padding:0 10px;border-radius:8px;border:1px solid #2b3b4e;background:#0d141c;color:#e8eef5;font-size:14px;outline:none}
.pw input:focus{border-color:#5ec9a6}.btn{display:inline-flex;align-items:center;justify-content:center;height:38px;padding:0 16px;border-radius:8px;border:1px solid #5ec9a6;background:rgba(94,201,166,.15);color:#8fe3c8;font-size:14px;cursor:pointer;text-decoration:none}
.btn:hover{background:rgba(94,201,166,.26)}.err{color:#e2796b;margin-top:10px;font-size:13px}
.row{display:flex;align-items:center;gap:12px;margin-top:12px;flex-wrap:wrap}.note{color:#6b7f94;font-size:12px}
</style></head>
<body><div class="box">
<div class="brand"><span id="site">VideoHub</span> · 分享链接</div>
<h1 id="title">加载中…</h1><div class="sub" id="sub"></div>
<video id="video" controls playsinline preload="metadata" hidden></video>
<div class="pw" id="pwbox" hidden>
  <div>此分享需要访问密码</div>
  <input id="pw" type="password" placeholder="请输入访问密码" autocomplete="off" maxlength="64">
  <button class="btn" id="pwbtn" type="button">验证并播放</button>
</div>
<div class="row"><a class="btn" id="dl" hidden download>下载视频</a><span class="note" id="note" hidden>本页面为受控分享，请勿录制或转发链接</span></div>
<div class="err" id="err" hidden></div>
</div>
<script>
(function(){
  var id = location.pathname.split('/').filter(Boolean).pop();
  function $(s){ return document.querySelector(s); }
  var key = '';
  try { key = sessionStorage.getItem('vh_share_' + id) || ''; } catch(e){}
  var info = null;
  function qs(){ return key ? ('?k=' + encodeURIComponent(key)) : ''; }
  function showErr(t){ var e = $('#err'); e.textContent = t; e.hidden = false; }
  function start(){
    fetch('/api/share/' + id).then(function(r){ return r.json().then(function(j){ return {ok: r.ok, j: j}; }); }).then(function(res){
      if (!res.ok || !res.j.ok) { $('#title').textContent = '分享不可用'; showErr((res.j && res.j.error) || '分享链接不存在或已失效'); return; }
      info = res.j;
      document.title = info.title + ' · ' + (info.site_name || 'VideoHub');
      $('#title').textContent = info.title;
      $('#site').textContent = info.site_name || 'VideoHub';
      $('#sub').textContent = info.expires_at ? ('有效期至 ' + new Date(info.expires_at * 1000).toLocaleString()) : '长期有效';
      if (info.has_password && !key) { $('#pwbox').hidden = false; $('#pw').focus(); return; }
      play();
    }).catch(function(e){ showErr('网络错误：' + e.message); });
  }
  function play(){
    $('#pwbox').hidden = true;
    var v = $('#video'); v.src = '/api/share/' + id + '/stream' + qs(); v.hidden = false;
    if (info && info.allow_download) { $('#dl').href = '/api/share/' + id + '/download' + qs(); $('#dl').hidden = false; }
    $('#note').hidden = false;
  }
  $('#pwbtn').addEventListener('click', function(){
    var pw = $('#pw').value;
    fetch('/api/share/' + id + '/auth', {method: 'POST', headers: {'Content-Type': 'application/json'}, body: JSON.stringify({password: pw})})
      .then(function(r){ return r.json().then(function(j){ return {ok: r.ok, j: j}; }); })
      .then(function(res){
        if (!res.ok || !res.j.ok) { showErr((res.j && res.j.error) || '访问密码错误'); return; }
        key = res.j.key || '';
        try { sessionStorage.setItem('vh_share_' + id, key); } catch(e){}
        $('#err').hidden = true;
        play();
      }).catch(function(e){ showErr('网络错误：' + e.message); });
  });
  $('#pw').addEventListener('keydown', function(e){ if (e.key === 'Enter') $('#pwbtn').click(); });
  start();
})();
</script></body></html>"##;

async fn share_page() -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from(SHARE_PAGE_HTML))
        .unwrap()
}

// ───────────────────────────── Prometheus 指标（管理员 Bearer 抓取） ─────────────────────────────

async fn admin_metrics(State(st): State<AppState>) -> Response {
    let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
    let now = now_secs();
    let q = |sql: &str| -> i64 { db.query_row(sql, [], |r| r.get(0)).unwrap_or(0) };
    let backups = list_backups(&st).len();
    let out = format!(
        "# HELP videohub_up 服务是否运行（1=运行）\n# TYPE videohub_up gauge\nvideohub_up 1\n\
# HELP videohub_videos_total 视频总数\n# TYPE videohub_videos_total gauge\nvideohub_videos_total {}\n\
# HELP videohub_users_total 普通用户数\n# TYPE videohub_users_total gauge\nvideohub_users_total {}\n\
# HELP videohub_sessions_total 有效会话数\n# TYPE videohub_sessions_total gauge\nvideohub_sessions_total {}\n\
# HELP videohub_shares_active 有效分享链接数\n# TYPE videohub_shares_active gauge\nvideohub_shares_active {}\n\
# HELP videohub_recycle_items 回收站条目数\n# TYPE videohub_recycle_items gauge\nvideohub_recycle_items {}\n\
# HELP videohub_backups_total 备份文件数\n# TYPE videohub_backups_total gauge\nvideohub_backups_total {}\n\
# HELP videohub_storage_library_bytes 媒体库视频总字节数\n# TYPE videohub_storage_library_bytes gauge\nvideohub_storage_library_bytes {}\n\
# HELP videohub_plays_total 播放事件总数\n# TYPE videohub_plays_total counter\nvideohub_plays_total {}\n\
# HELP videohub_plays_24h 近 24 小时播放次数\n# TYPE videohub_plays_24h gauge\nvideohub_plays_24h {}\n\
# HELP videohub_audit_logs_total 审计日志条数\n# TYPE videohub_audit_logs_total gauge\nvideohub_audit_logs_total {}\n\
# HELP videohub_variants 转码版本数（ready/generating/error）\n# TYPE videohub_variants gauge\nvideohub_variants{{status=\"ready\"}} {}\nvideohub_variants{{status=\"generating\"}} {}\nvideohub_variants{{status=\"error\"}} {}\n\
# HELP videohub_download_requests_pending 待审核下载申请数\n# TYPE videohub_download_requests_pending gauge\nvideohub_download_requests_pending {}\n\
# HELP videohub_build_info 版本信息\n# TYPE videohub_build_info gauge\nvideohub_build_info{{version=\"{}\"}} 1\n",
        q("SELECT COUNT(*) FROM videos"),
        q("SELECT COUNT(*) FROM users"),
        q(&format!("SELECT COUNT(*) FROM sessions WHERE created_at >= {}", now - 30 * 86400)),
        q(&format!("SELECT COUNT(*) FROM shares WHERE revoked=0 AND (expires_at=0 OR expires_at>={})", now)),
        q("SELECT COUNT(*) FROM recycle_bin"),
        backups,
        q("SELECT COALESCE(SUM(size),0) FROM videos"),
        q("SELECT COUNT(*) FROM play_events"),
        q(&format!("SELECT COUNT(*) FROM play_events WHERE ts >= {}", now - 86400)),
        q("SELECT COUNT(*) FROM audit_logs"),
        q("SELECT COUNT(*) FROM video_variants WHERE status='ready'"),
        q("SELECT COUNT(*) FROM video_variants WHERE status='generating'"),
        q("SELECT COUNT(*) FROM video_variants WHERE status='error'"),
        q("SELECT COUNT(*) FROM download_requests WHERE status='pending'"),
        VERSION
    );
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/plain; version=0.0.4; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from(out))
        .unwrap()
}

// ───────────────────────────── 异常提醒推送（Webhook：企业微信 / 钉钉 / 飞书 / 通用） ─────────────────────────────

const NOTIFY_EVENTS: [(&str, &str); 3] = [
    ("login_fail", "登录失败"),
    ("login_lock", "登录锁定"),
    ("video_delete", "删除视频"),
];

#[derive(Clone)]
struct NotifyCfg {
    enabled: bool,
    kind: String,
    url: String,
    events: Vec<String>,
}

fn notify_cfg_from_db(db: &Connection) -> NotifyCfg {
    let enabled = setting_get(db, "notify_enabled").map(|v| v == "1").unwrap_or(false);
    let kind = setting_get(db, "notify_kind").unwrap_or_else(|| "generic".into());
    let url = setting_get(db, "notify_url").unwrap_or_default();
    let events: Vec<String> = setting_get(db, "notify_events")
        .unwrap_or_else(|| NOTIFY_EVENTS.iter().map(|e| e.0.to_string()).collect::<Vec<_>>().join(","))
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| NOTIFY_EVENTS.iter().any(|e| e.0 == s))
        .collect();
    NotifyCfg { enabled, kind, url, events }
}

fn notify_cfg_json(cfg: &NotifyCfg) -> Value {
    json!({
        "enabled": cfg.enabled, "kind": cfg.kind, "url": cfg.url, "events": cfg.events,
        "event_options": NOTIFY_EVENTS.iter().map(|(k, l)| json!({"key": k, "label": l})).collect::<Vec<_>>()
    })
}

fn notify_event_key(action: &str) -> Option<&'static str> {
    NOTIFY_EVENTS.iter().find(|(_, label)| *label == action).map(|(k, _)| *k)
}

fn notify_payload(kind: &str, text: &str, action: &str) -> Value {
    let content = format!("【VideoHub 异常提醒】{text}");
    match kind {
        "wecom" | "dingtalk" => json!({"msgtype": "text", "text": {"content": content}}),
        "feishu" => json!({"msg_type": "text", "content": {"text": content}}),
        _ => json!({"event": action, "title": "VideoHub 异常提醒", "text": text, "time": now_secs()}),
    }
}

/// 用系统 curl 发送 Webhook（POST JSON，8 秒超时，2xx 视为成功）
fn notify_send_blocking(kind: &str, url: &str, text: &str, action: &str) -> Result<String, String> {
    let payload = notify_payload(kind, text, action).to_string();
    let out = std::process::Command::new("curl")
        .args([
            "-sS", "-m", "8", "-o", "/dev/null", "-w", "%{http_code}", "-X", "POST",
            "-H", "Content-Type: application/json", "-d", &payload, url,
        ])
        .output();
    match out {
        Ok(o) => {
            let code = String::from_utf8_lossy(&o.stdout).trim().to_string();
            if o.status.success() && code.starts_with('2') {
                Ok(format!("已推送（HTTP {code}）"))
            } else {
                let err = String::from_utf8_lossy(&o.stderr).trim().to_string();
                let detail = if err.is_empty() { String::new() } else { format!("，{err}") };
                Err(format!(
                    "推送失败（HTTP {}）{}",
                    if code.is_empty() { "-" } else { code.as_str() },
                    detail
                ))
            }
        }
        Err(e) => Err(format!("无法执行 curl：{e}")),
    }
}

async fn admin_notify_get(State(st): State<AppState>) -> Json<Value> {
    let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
    Json(notify_cfg_json(&notify_cfg_from_db(&db)))
}

#[derive(Deserialize)]
struct NotifyBody {
    enabled: bool,
    kind: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    events: Vec<String>,
}

async fn admin_notify_put(
    State(st): State<AppState>,
    Extension(ci): Extension<ClientIp>,
    Json(b): Json<NotifyBody>,
) -> Response {
    let kind = b.kind.trim().to_lowercase();
    if !matches!(kind.as_str(), "generic" | "wecom" | "dingtalk" | "feishu") {
        return err_json(StatusCode::BAD_REQUEST, "推送方式仅支持 generic / wecom / dingtalk / feishu");
    }
    let url = b.url.trim().to_string();
    let url_ok = url.is_empty() || ((url.starts_with("http://") || url.starts_with("https://")) && url.len() <= 500 && !url.chars().any(|c| c.is_whitespace()));
    if !url_ok {
        return err_json(StatusCode::BAD_REQUEST, "Webhook 地址需以 http:// 或 https:// 开头、≤500 字符且不含空白");
    }
    if b.enabled && url.is_empty() {
        return err_json(StatusCode::BAD_REQUEST, "启用推送时必须填写 Webhook 地址");
    }
    let mut events: Vec<String> = b
        .events
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| NOTIFY_EVENTS.iter().any(|e| e.0 == s))
        .collect();
    events.sort();
    events.dedup();
    let cfg = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let _ = setting_set(&db, "notify_enabled", if b.enabled { "1" } else { "0" });
        let _ = setting_set(&db, "notify_kind", &kind);
        let _ = setting_set(&db, "notify_url", &url);
        let _ = setting_set(&db, "notify_events", &events.join(","));
        notify_cfg_from_db(&db)
    };
    audit_log(
        &st,
        &ci.0,
        "admin",
        "admin",
        "修改通知设置",
        "",
        &format!(
            "{} · 方式 {} · 事件 {}",
            if b.enabled { "启用" } else { "关闭" },
            kind,
            if events.is_empty() { "无".to_string() } else { events.join(",") }
        ),
    );
    Json(json!({"ok": true, "notify": notify_cfg_json(&cfg)})).into_response()
}

/// 按已保存配置发送一条测试通知（不论启用开关是否打开）
async fn admin_notify_test(State(st): State<AppState>, Extension(ci): Extension<ClientIp>) -> Response {
    let cfg = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        notify_cfg_from_db(&db)
    };
    if cfg.url.is_empty() {
        return err_json(StatusCode::BAD_REQUEST, "请先保存 Webhook 地址");
    }
    let kind = cfg.kind.clone();
    let url = cfg.url.clone();
    let text = "这是一条来自 VideoHub 的测试通知，接入正常。".to_string();
    let res = tokio::task::spawn_blocking(move || notify_send_blocking(&kind, &url, &text, "test"))
        .await
        .unwrap_or_else(|e| Err(e.to_string()));
    match res {
        Ok(msg) => {
            audit_log(&st, &ci.0, "admin", "admin", "测试通知推送", "成功", &msg);
            Json(json!({"ok": true, "message": msg})).into_response()
        }
        Err(e) => {
            audit_log(&st, &ci.0, "admin", "admin", "测试通知推送", "失败", &e.chars().take(200).collect::<String>());
            Json(json!({"ok": false, "message": e})).into_response()
        }
    }
}

/// 检查近 24 小时异常并按配置推送（同一事件 6 小时内最多推送一次；未启用或未配置网址直接返回）
async fn notify_check(st: &AppState) {
    let (cfg, warns) = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        (notify_cfg_from_db(&db), compute_warnings(&db))
    };
    if !cfg.enabled || cfg.url.is_empty() {
        return;
    }
    let now = now_secs();
    for w in &warns {
        let key = match notify_event_key(w.action) {
            Some(k) => k,
            None => continue,
        };
        if !cfg.events.iter().any(|e| e == key) {
            continue;
        }
        let skey = format!("notify_sent_{key}");
        let last: i64 = {
            let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
            setting_get(&db, &skey).and_then(|v| v.parse::<i64>().ok()).unwrap_or(0)
        };
        if now - last < 6 * 3600 {
            continue;
        }
        let kind = cfg.kind.clone();
        let url = cfg.url.clone();
        let text = w.text.clone();
        let action = w.action.to_string();
        let res = tokio::task::spawn_blocking(move || notify_send_blocking(&kind, &url, &text, &action))
            .await
            .unwrap_or_else(|e| Err(e.to_string()));
        if res.is_ok() {
            let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
            let _ = setting_set(&db, &skey, &now.to_string());
        }
    }
}

// ───────────────────────────── 定时任务（自动重扫 / 自动备份 / 自动清理） ─────────────────────────────

fn task_i64(db: &Connection, key: &str, default: i64) -> i64 {
    setting_get(db, key).and_then(|v| v.parse::<i64>().ok()).unwrap_or(default)
}

fn task_bool(db: &Connection, key: &str) -> bool {
    setting_get(db, key).map(|v| v == "1").unwrap_or(false)
}

fn record_task(st: &AppState, task: &str, now: i64, summary: &str) {
    let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
    let _ = setting_set(&db, &format!("task_{task}_last_at"), &now.to_string());
    let _ = setting_set(&db, &format!("task_{task}_last_result"), summary);
}

fn tasks_info_json(db: &Connection) -> Value {
    let now = now_secs();
    let scan_on = task_bool(db, "task_scan_enabled");
    let scan_int = task_i64(db, "task_scan_interval_hours", 24).clamp(1, 168);
    let scan_last = task_i64(db, "task_scan_last_at", 0);
    let bk_on = task_bool(db, "task_backup_enabled");
    let bk_int = task_i64(db, "task_backup_interval_hours", 24).clamp(1, 168);
    let bk_last = task_i64(db, "task_backup_last_at", 0);
    let bk_keep = task_i64(db, "task_backup_keep", 7).clamp(1, 50);
    let cl_on = task_bool(db, "task_cleanup_enabled");
    let cl_int = task_i64(db, "task_cleanup_interval_hours", 24).clamp(1, 168);
    let cl_last = task_i64(db, "task_cleanup_last_at", 0);
    json!({
        "server_time": now,
        "scan": {
            "enabled": scan_on, "interval_hours": scan_int, "last_at": scan_last,
            "last_result": setting_get(db, "task_scan_last_result").unwrap_or_default(),
            "next_at": if scan_on { if scan_last > 0 { scan_last + scan_int * 3600 } else { now } } else { 0 }
        },
        "backup": {
            "enabled": bk_on, "interval_hours": bk_int, "keep": bk_keep, "last_at": bk_last,
            "last_result": setting_get(db, "task_backup_last_result").unwrap_or_default(),
            "next_at": if bk_on { if bk_last > 0 { bk_last + bk_int * 3600 } else { now } } else { 0 }
        },
        "cleanup": {
            "enabled": cl_on, "interval_hours": cl_int, "last_at": cl_last,
            "recycle_keep_days": task_i64(db, "task_recycle_keep_days", 30).clamp(1, 3650),
            "audit_keep_days": task_i64(db, "task_audit_keep_days", 0).clamp(0, 3650),
            "last_result": setting_get(db, "task_cleanup_last_result").unwrap_or_default(),
            "next_at": if cl_on { if cl_last > 0 { cl_last + cl_int * 3600 } else { now } } else { 0 }
        }
    })
}

async fn admin_tasks_get(State(st): State<AppState>) -> Json<Value> {
    let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
    Json(tasks_info_json(&db))
}

#[derive(Deserialize)]
struct TasksBody {
    scan_enabled: bool,
    scan_interval_hours: i64,
    backup_enabled: bool,
    backup_interval_hours: i64,
    backup_keep: i64,
    cleanup_enabled: bool,
    cleanup_interval_hours: i64,
    recycle_keep_days: i64,
    audit_keep_days: i64,
}

async fn admin_tasks_put(
    State(st): State<AppState>,
    Extension(ci): Extension<ClientIp>,
    Json(b): Json<TasksBody>,
) -> Response {
    let checks = [
        (b.scan_interval_hours, 1, 168, "自动重扫间隔需为 1–168 小时"),
        (b.backup_interval_hours, 1, 168, "自动备份间隔需为 1–168 小时"),
        (b.backup_keep, 1, 50, "备份保留份数需为 1–50"),
        (b.cleanup_interval_hours, 1, 168, "自动清理间隔需为 1–168 小时"),
        (b.recycle_keep_days, 1, 3650, "回收站保留天数需为 1–3650"),
        (b.audit_keep_days, 0, 3650, "审计保留天数需为 0–3650（0 表示不自动清理）"),
    ];
    for (v, lo, hi, msg) in checks {
        if !(lo..=hi).contains(&v) {
            return err_json(StatusCode::BAD_REQUEST, msg);
        }
    }
    let tasks = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let _ = setting_set(&db, "task_scan_enabled", if b.scan_enabled { "1" } else { "0" });
        let _ = setting_set(&db, "task_scan_interval_hours", &b.scan_interval_hours.to_string());
        let _ = setting_set(&db, "task_backup_enabled", if b.backup_enabled { "1" } else { "0" });
        let _ = setting_set(&db, "task_backup_interval_hours", &b.backup_interval_hours.to_string());
        let _ = setting_set(&db, "task_backup_keep", &b.backup_keep.to_string());
        let _ = setting_set(&db, "task_cleanup_enabled", if b.cleanup_enabled { "1" } else { "0" });
        let _ = setting_set(&db, "task_cleanup_interval_hours", &b.cleanup_interval_hours.to_string());
        let _ = setting_set(&db, "task_recycle_keep_days", &b.recycle_keep_days.to_string());
        let _ = setting_set(&db, "task_audit_keep_days", &b.audit_keep_days.to_string());
        tasks_info_json(&db)
    };
    audit_log(
        &st,
        &ci.0,
        "admin",
        "admin",
        "修改定时任务设置",
        "",
        &format!(
            "重扫：{} 每 {} 小时；备份：{} 每 {} 小时保留 {} 份；清理：{} 每 {} 小时（回收站 {} 天、审计 {} 天）",
            if b.scan_enabled { "开" } else { "关" }, b.scan_interval_hours,
            if b.backup_enabled { "开" } else { "关" }, b.backup_interval_hours, b.backup_keep,
            if b.cleanup_enabled { "开" } else { "关" }, b.cleanup_interval_hours,
            b.recycle_keep_days, b.audit_keep_days
        ),
    );
    Json(json!({"ok": true, "tasks": tasks})).into_response()
}

/// 自动清理：过期回收站、孤儿缩略图/清晰度目录、过期会话、过期审计、遗留临时目录
fn run_cleanup(st: &AppState, recycle_keep_days: i64, audit_keep_days: i64) -> Value {
    let now = now_secs();
    // 1) 回收站过期条目
    let expired: Vec<RecycleRow> = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let mut v = Vec::new();
        if let Ok(mut stmt) = db.prepare(
            "SELECT id, video_id, title, rel, recycle_path, path, deleted_at FROM recycle_bin WHERE deleted_at < ?1 ORDER BY id",
        ) {
            if let Ok(iter) = stmt.query_map(params![now - recycle_keep_days * 86400], |r| {
                Ok(RecycleRow {
                    id: r.get(0)?,
                    video_id: r.get(1)?,
                    title: r.get(2)?,
                    rel: r.get(3)?,
                    recycle_path: r.get(4)?,
                    path: r.get(5)?,
                    deleted_at: r.get(6)?,
                })
            }) {
                for x in iter.flatten() {
                    v.push(x);
                }
            }
        }
        v
    };
    let mut recycle_purged = 0usize;
    for rec in &expired {
        purge_recycle_item(st, rec);
        recycle_purged += 1;
    }
    // 2) 孤儿缩略图与清晰度目录（回收站里的视频仍保留，避免恢复后丢缓存）
    let keep_ids: HashSet<String> = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let mut s: HashSet<String> = HashSet::new();
        if let Ok(mut stmt) = db.prepare("SELECT id FROM videos") {
            if let Ok(iter) = stmt.query_map([], |r| r.get::<_, String>(0)) {
                for x in iter.flatten() {
                    s.insert(x);
                }
            }
        }
        if let Ok(mut stmt) = db.prepare("SELECT video_id FROM recycle_bin") {
            if let Ok(iter) = stmt.query_map([], |r| r.get::<_, String>(0)) {
                for x in iter.flatten() {
                    s.insert(x);
                }
            }
        }
        s
    };
    let mut orphan_thumbs = 0usize;
    if let Ok(rd) = fs::read_dir(st.cfg.data.join("thumbs")) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if let Some(stem) = name.strip_suffix(".jpg") {
                if !keep_ids.contains(stem) && fs::remove_file(e.path()).is_ok() {
                    orphan_thumbs += 1;
                }
            }
        }
    }
    let mut orphan_variants = 0usize;
    if let Ok(rd) = fs::read_dir(st.cfg.data.join("variants")) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if e.path().is_dir() && !keep_ids.contains(&name) && fs::remove_dir_all(e.path()).is_ok() {
                orphan_variants += 1;
            }
        }
    }
    // 进度条预览帧缓存目录（thumbs/preview/<视频id>）：只清理不存在视频（含回收站内）的目录
    let mut orphan_previews = 0usize;
    if let Ok(rd) = fs::read_dir(st.cfg.data.join("thumbs").join("preview")) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if e.path().is_dir() && !keep_ids.contains(&name) && fs::remove_dir_all(e.path()).is_ok() {
                orphan_previews += 1;
            }
        }
    }
    // 3) 过期会话（30 天）与审计保留
    let (expired_sessions, audit_deleted): (usize, usize) = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let s = db
            .execute("DELETE FROM sessions WHERE created_at < ?1", params![now - 30 * 86400])
            .unwrap_or(0);
        let a = if audit_keep_days > 0 {
            db.execute("DELETE FROM audit_logs WHERE ts < ?1", params![now - audit_keep_days * 86400])
                .unwrap_or(0)
        } else {
            0
        };
        (s, a)
    };
    // 4) 遗留超过 1 小时的备份/恢复临时目录
    let mut tmp_removed = 0usize;
    if let Ok(rd) = fs::read_dir(&st.cfg.data) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if name.starts_with("backup-tmp-") || name.starts_with("restore-tmp-") {
                let old = e
                    .metadata()
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| now - d.as_secs() as i64 > 3600)
                    .unwrap_or(false);
                if old && fs::remove_dir_all(e.path()).is_ok() {
                    tmp_removed += 1;
                }
            }
        }
    }
    let summary = format!(
        "清理完成：回收站过期 {} 个、孤儿缩略图 {} 个、孤儿清晰度目录 {} 个、孤儿预览目录 {} 个、过期会话 {} 个、过期审计 {} 条、临时目录 {} 个",
        recycle_purged, orphan_thumbs, orphan_variants, orphan_previews, expired_sessions, audit_deleted, tmp_removed
    );
    json!({
        "ok": true,
        "recycle_purged": recycle_purged,
        "orphan_thumbs": orphan_thumbs,
        "orphan_variants": orphan_variants,
        "orphan_previews": orphan_previews,
        "expired_sessions": expired_sessions,
        "audit_deleted": audit_deleted,
        "tmp_removed": tmp_removed,
        "summary": summary
    })
}

/// 同步执行一个维护任务并记录 last_at / last_result 与审计
fn run_task(st: &AppState, task: &str, uname: &str, role: &str, ip: &str) -> Result<Value, String> {
    let now = now_secs();
    match task {
        "scan" => {
            let v = do_scan(st)?;
            let summary = format!(
                "共 {} 个视频（新增 {}，更新 {}，移除 {}）",
                v["total"], v["added"], v["updated"], v["removed"]
            );
            record_task(st, "scan", now, &summary);
            audit_log(st, ip, uname, role, "定时任务", "重扫媒体库", &summary);
            Ok(json!({"ok": true, "task": "scan", "summary": summary, "result": v}))
        }
        "backup" => {
            let keep = {
                let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
                task_i64(&db, "task_backup_keep", 7).clamp(1, 50) as usize
            };
            let v = create_backup(st, keep)?;
            let summary = format!(
                "已创建备份 {}（{}）",
                v["name"].as_str().unwrap_or(""),
                fmt_bytes(v["size"].as_i64().unwrap_or(0))
            );
            record_task(st, "backup", now, &summary);
            audit_log(st, ip, uname, role, "定时任务", "自动备份", &summary);
            Ok(json!({"ok": true, "task": "backup", "summary": summary, "result": v}))
        }
        "cleanup" => {
            let (rdays, adays) = {
                let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
                (
                    task_i64(&db, "task_recycle_keep_days", 30).clamp(1, 3650),
                    task_i64(&db, "task_audit_keep_days", 0).clamp(0, 3650),
                )
            };
            let v = run_cleanup(st, rdays, adays);
            let summary = v["summary"].as_str().unwrap_or("").to_string();
            record_task(st, "cleanup", now, &summary);
            audit_log(st, ip, uname, role, "定时任务", "自动清理", &summary);
            Ok(json!({"ok": true, "task": "cleanup", "summary": summary, "result": v}))
        }
        _ => Err("未知任务（可选 scan / backup / cleanup）".into()),
    }
}

#[derive(Deserialize)]
struct RunTaskBody {
    task: String,
}

async fn admin_tasks_run(
    State(st): State<AppState>,
    Extension(ci): Extension<ClientIp>,
    Json(b): Json<RunTaskBody>,
) -> Response {
    let task = b.task.trim().to_lowercase();
    if !matches!(task.as_str(), "scan" | "backup" | "cleanup") {
        return err_json(StatusCode::BAD_REQUEST, "未知任务（可选 scan / backup / cleanup）");
    }
    let st2 = st.clone();
    let t = task.clone();
    let ip = ci.0.clone();
    let res = tokio::task::spawn_blocking(move || run_task(&st2, &t, "admin", "admin", &ip)).await;
    match res {
        Ok(Ok(v)) => {
            if task == "scan" {
                auto_enqueue_variants(&st).await;
            }
            Json(v).into_response()
        }
        Ok(Err(e)) => {
            record_task(&st, &task, now_secs(), &format!("失败：{e}"));
            audit_log(&st, &ci.0, "admin", "admin", "定时任务", &task, &format!("失败：{e}"));
            err_json(StatusCode::INTERNAL_SERVER_ERROR, &e)
        }
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, &format!("任务异常：{e}")),
    }
}

// ───────────────────────────── 异常提醒计算（运营统计 + 推送共用） ─────────────────────────────

struct WarnItem {
    level: &'static str,
    action: &'static str,
    count: i64,
    text: String,
}

/// 近 24 小时审计异常：登录失败 ≥5、登录锁定 ≥1、删除视频 ≥3
fn compute_warnings(db: &Connection) -> Vec<WarnItem> {
    let since = now_secs() - 86400;
    let mut out: Vec<WarnItem> = Vec::new();
    let fails: i64 = db
        .query_row("SELECT COUNT(*) FROM audit_logs WHERE action='登录失败' AND ts >= ?1", params![since], |r| r.get(0))
        .unwrap_or(0);
    if fails >= 5 {
        out.push(WarnItem {
            level: "warn",
            action: "登录失败",
            count: fails,
            text: format!("近 24 小时登录失败 {fails} 次，请留意异常登录尝试"),
        });
    }
    let locks: i64 = db
        .query_row("SELECT COUNT(*) FROM audit_logs WHERE action='登录锁定' AND ts >= ?1", params![since], |r| r.get(0))
        .unwrap_or(0);
    if locks >= 1 {
        out.push(WarnItem {
            level: "warn",
            action: "登录锁定",
            count: locks,
            text: format!("近 24 小时触发登录锁定 {locks} 次（失败次数过多被限速）"),
        });
    }
    let dels: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM audit_logs WHERE action='删除视频' AND detail NOT LIKE '被拒%' AND ts >= ?1",
            params![since],
            |r| r.get(0),
        )
        .unwrap_or(0);
    if dels >= 3 {
        out.push(WarnItem {
            level: "info",
            action: "删除视频",
            count: dels,
            text: format!("近 24 小时删除视频 {dels} 个，请确认是否为预期操作"),
        });
    }
    out
}

#[derive(Deserialize)]
struct GrantItem {
    group_id: i64,
    perms: i64,
}
#[derive(Deserialize)]
struct GrantsBody {
    grants: Vec<GrantItem>,
}

async fn admin_user_grants(
    State(st): State<AppState>,
    Extension(ci): Extension<ClientIp>,
    Path(id): Path<i64>,
    Json(body): Json<GrantsBody>,
) -> Response {
    let mut db = st.db.lock().unwrap_or_else(|p| p.into_inner());
    let uname: Option<String> = db
        .query_row("SELECT username FROM users WHERE id=?1", params![id], |r| r.get(0))
        .ok();
    if uname.is_none() {
        return err_json(StatusCode::NOT_FOUND, "用户不存在");
    }
    let uname = uname.unwrap_or_default();
    let mut cleaned: Vec<(i64, i64)> = Vec::new();
    for g in &body.grants {
        let p = g.perms & P_ALL;
        if p == 0 {
            continue;
        }
        let ge: bool = db
            .query_row("SELECT 1 FROM groups WHERE id=?1", params![g.group_id], |_| Ok(true))
            .unwrap_or(false);
        if !ge {
            return err_json(StatusCode::BAD_REQUEST, &format!("分组 {} 不存在", g.group_id));
        }
        if !cleaned.iter().any(|(gid, _)| *gid == g.group_id) {
            cleaned.push((g.group_id, p));
        }
    }
    let tx = match db.transaction() {
        Ok(t) => t,
        Err(e) => return err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    };
    if let Err(e) = tx.execute("DELETE FROM user_groups WHERE user_id=?1", params![id]) {
        return err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
    }
    for (gid, p) in &cleaned {
        if let Err(e) = tx.execute(
            "INSERT INTO user_groups(user_id, group_id, perms) VALUES(?1, ?2, ?3)",
            params![id, gid, p],
        ) {
            return err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
        }
    }
    if let Err(e) = tx.commit() {
        return err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
    }
    let detail: String = cleaned
        .iter()
        .map(|(g, p)| format!("分组{g}:权限{p}"))
        .collect::<Vec<_>>()
        .join("，");
    audit_log(
        &st,
        &ci.0,
        "admin",
        "admin",
        "分配权限",
        &uname,
        &format!("授权 {} 个分组{}", cleaned.len(), if detail.is_empty() { "（全部取消）".into() } else { format!("：{detail}") }),
    );
    Json(json!({ "ok": true, "count": cleaned.len() })).into_response()
}

#[derive(Deserialize)]
struct PasswordBody {
    password: String,
}

async fn admin_user_password(
    State(st): State<AppState>,
    Extension(ci): Extension<ClientIp>,
    Path(id): Path<i64>,
    Json(b): Json<PasswordBody>,
) -> Response {
    let (uname, pol) = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let u: Option<String> = db
            .query_row("SELECT username FROM users WHERE id=?1", params![id], |r| r.get(0))
            .ok();
        match u {
            Some(name) => (name, policy_of(&db, id)),
            None => return err_json(StatusCode::NOT_FOUND, "用户不存在"),
        }
    };
    if let Err(e) = validate_password_by_policy(&b.password, &pol, &uname) {
        return err_json(
            StatusCode::BAD_REQUEST,
            &format!("{e}（该用户密码策略：{}）", policy_text(&pol)),
        );
    }
    let password = b.password.clone();
    let hash = match tokio::task::spawn_blocking(move || hash_password(&password)).await {
        Ok(Some(h)) => h,
        _ => return err_json(StatusCode::INTERNAL_SERVER_ERROR, "密码哈希失败"),
    };
    let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
    match db.execute(
        "UPDATE users SET pass_hash=?2, pass_changed_at=?3 WHERE id=?1",
        params![id, hash, now_secs()],
    ) {
        Ok(0) => err_json(StatusCode::NOT_FOUND, "用户不存在"),
        Ok(_) => {
            let _ = db.execute(
                "DELETE FROM sessions WHERE role='user' AND user_id=?1",
                params![id],
            );
            audit_log(
                &st,
                &ci.0,
                "admin",
                "admin",
                "重置密码",
                &uname,
                &format!("旧会话已失效；新密码符合策略：{}", policy_text(&pol)),
            );
            Json(json!({ "ok": true })).into_response()
        }
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

#[derive(Deserialize)]
struct GroupBody {
    name: String,
    #[serde(default)]
    quota_gb: Option<f64>,
    #[serde(default)]
    policy: Option<String>,
}

fn clean_group_name(raw: &str) -> Result<String, String> {
    let name = raw.trim().to_string();
    if name.is_empty() || name.chars().count() > 40 {
        return Err("分组名称需为 1–40 个字符".into());
    }
    Ok(name)
}

/// 资源不足时的处理策略：reject 拒绝 / oldest 覆盖最久远对象 / choose 由上传者选择覆盖对象
fn clean_policy(p: Option<&str>) -> Result<&'static str, String> {
    match p.unwrap_or("reject") {
        "reject" => Ok("reject"),
        "oldest" => Ok("oldest"),
        "choose" => Ok("choose"),
        other => Err(format!("未知的资源不足处理策略: {other}")),
    }
}

fn gb_to_bytes(gb: f64) -> Option<i64> {
    if !gb.is_finite() || gb < 0.0 || gb > 1_000_000.0 {
        return None;
    }
    Some((gb * 1024.0 * 1024.0 * 1024.0).round() as i64)
}

async fn admin_group_create(
    State(st): State<AppState>,
    Extension(ci): Extension<ClientIp>,
    Json(b): Json<GroupBody>,
) -> Response {
    let name = match clean_group_name(&b.name) {
        Ok(n) => n,
        Err(e) => return err_json(StatusCode::BAD_REQUEST, &e),
    };
    let policy = match clean_policy(b.policy.as_deref()) {
        Ok(p) => p,
        Err(e) => return err_json(StatusCode::BAD_REQUEST, &e),
    };
    let quota_bytes = match gb_to_bytes(b.quota_gb.unwrap_or(0.0)) {
        Some(v) => v,
        None => return err_json(StatusCode::BAD_REQUEST, "资源上限无效（单位 GB，0 表示不限）"),
    };
    let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
    match db.execute(
        "INSERT INTO groups(name, created_at, quota_bytes, policy) VALUES(?1, ?2, ?3, ?4)",
        params![name, now_secs(), quota_bytes, policy],
    ) {
        Ok(_) => {
            let id = db.last_insert_rowid();
            audit_log(
                &st,
                &ci.0,
                "admin",
                "admin",
                "创建分组",
                &name,
                &format!("上限 {}，不足策略 {}", if quota_bytes > 0 { fmt_bytes(quota_bytes) } else { "不限".into() }, policy),
            );
            Json(json!({ "id": id, "name": name, "quota_bytes": quota_bytes, "policy": policy })).into_response()
        }
        Err(e) if e.to_string().contains("UNIQUE") => {
            err_json(StatusCode::CONFLICT, "分组名已存在")
        }
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, &format!("创建失败: {e}")),
    }
}

#[derive(Deserialize)]
struct QuotaBody {
    quota_gb: f64,
    #[serde(default)]
    policy: Option<String>,
}

async fn admin_group_quota(
    State(st): State<AppState>,
    Extension(ci): Extension<ClientIp>,
    Path(id): Path<i64>,
    Json(b): Json<QuotaBody>,
) -> Response {
    let quota_bytes = match gb_to_bytes(b.quota_gb) {
        Some(v) => v,
        None => return err_json(StatusCode::BAD_REQUEST, "资源上限无效（单位 GB，0 表示不限）"),
    };
    let cur: Option<(String, String)> = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        db.query_row("SELECT policy, name FROM groups WHERE id=?1", params![id], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .ok()
    };
    let (cur_policy, gname) = match cur {
        Some(p) => p,
        None => return err_json(StatusCode::NOT_FOUND, "分组不存在"),
    };
    let policy = match clean_policy(Some(b.policy.as_deref().unwrap_or(&cur_policy))) {
        Ok(p) => p,
        Err(e) => return err_json(StatusCode::BAD_REQUEST, &e),
    };
    let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
    match db.execute(
        "UPDATE groups SET quota_bytes=?2, policy=?3 WHERE id=?1",
        params![id, quota_bytes, policy],
    ) {
        Ok(0) => err_json(StatusCode::NOT_FOUND, "分组不存在"),
        Ok(_) => {
            audit_log(
                &st,
                &ci.0,
                "admin",
                "admin",
                "修改限额与策略",
                &gname,
                &format!("上限 {}，不足策略 {}→{}", if quota_bytes > 0 { fmt_bytes(quota_bytes) } else { "不限".into() }, cur_policy, policy),
            );
            Json(json!({ "ok": true, "id": id, "quota_bytes": quota_bytes, "policy": policy })).into_response()
        }
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

// 给分组追加存储资源（quota += delta），并记录追加历史；仅管理员
#[derive(Deserialize)]
struct AddStorageBody {
    amount_gb: f64,
    #[serde(default)]
    note: String,
}

const MAX_QUOTA_BYTES: i64 = 1_000_000 * 1024 * 1024 * 1024; // 上限封顶 100 万 GB

async fn admin_group_add_storage(
    State(st): State<AppState>,
    Extension(ci): Extension<ClientIp>,
    Path(id): Path<i64>,
    Json(b): Json<AddStorageBody>,
) -> Response {
    let delta = match gb_to_bytes(b.amount_gb) {
        Some(v) if v > 0 => v,
        _ => return err_json(StatusCode::BAD_REQUEST, "追加容量需为大于 0 的数值（单位 GB）"),
    };
    let note: String = b.note.trim().chars().take(100).collect();
    let mut db = st.db.lock().unwrap_or_else(|p| p.into_inner());
    let row: Option<(i64, String)> = db
        .query_row("SELECT quota_bytes, name FROM groups WHERE id=?1", params![id], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
        })
        .ok();
    let (cur, gname) = match row {
        Some(c) => c,
        None => return err_json(StatusCode::NOT_FOUND, "分组不存在"),
    };
    if cur <= 0 {
        return err_json(
            StatusCode::BAD_REQUEST,
            "该分组当前为不限（上限为 0），请先用「限额」设置上限后再追加资源",
        );
    }
    let after = match cur.checked_add(delta) {
        Some(v) if v <= MAX_QUOTA_BYTES => v,
        _ => return err_json(StatusCode::BAD_REQUEST, "追加后超过最大可设置上限（1,000,000 GB）"),
    };
    let tx = match db.transaction() {
        Ok(t) => t,
        Err(e) => return err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    };
    if let Err(e) = tx.execute("UPDATE groups SET quota_bytes=?2 WHERE id=?1", params![id, after]) {
        return err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
    }
    if let Err(e) = tx.execute(
        "INSERT INTO storage_allocations(group_id, delta_bytes, quota_before, quota_after, operator, note, created_at)
         VALUES(?1,?2,?3,?4,?5,?6,?7)",
        params![id, delta, cur, after, "admin", note, now_secs()],
    ) {
        return err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
    }
    if let Err(e) = tx.commit() {
        return err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
    }
    audit_log(
        &st,
        &ci.0,
        "admin",
        "admin",
        "增加资源",
        &gname,
        &format!(
            "追加 {} GB：上限 {} → {}{}",
            b.amount_gb,
            fmt_bytes(cur),
            fmt_bytes(after),
            if note.is_empty() { String::new() } else { format!("（{note}）") }
        ),
    );
    Json(json!({
        "ok": true,
        "group_id": id,
        "delta_bytes": delta,
        "quota_before": cur,
        "quota_after": after,
    }))
    .into_response()
}

// 分组存储追加历史（最近 20 条，新的在前）
async fn admin_group_allocations(State(st): State<AppState>, Path(id): Path<i64>) -> Json<Value> {
    let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
    let exists: bool = db
        .query_row("SELECT 1 FROM groups WHERE id=?1", params![id], |_| Ok(true))
        .unwrap_or(false);
    if !exists {
        return Json(json!({"error": "分组不存在", "allocations": []}));
    }
    let mut out: Vec<Value> = Vec::new();
    if let Ok(mut stmt) = db.prepare(
        "SELECT delta_bytes, quota_before, quota_after, note, created_at FROM storage_allocations
         WHERE group_id=?1 ORDER BY id DESC LIMIT 20",
    ) {
        if let Ok(iter) = stmt.query_map(params![id], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, i64>(4)?,
            ))
        }) {
            for (delta, before, after, note, created) in iter.flatten() {
                out.push(json!({
                    "delta_bytes": delta, "quota_before": before, "quota_after": after,
                    "note": note, "created_at": created
                }));
            }
        }
    }
    Json(json!({"group_id": id, "allocations": out}))
}

async fn admin_group_rename(
    State(st): State<AppState>,
    Extension(ci): Extension<ClientIp>,
    Path(id): Path<i64>,
    Json(b): Json<GroupBody>,
) -> Response {
    let name = match clean_group_name(&b.name) {
        Ok(n) => n,
        Err(e) => return err_json(StatusCode::BAD_REQUEST, &e),
    };
    let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
    match db.execute(
        "UPDATE groups SET name=?2 WHERE id=?1",
        params![id, name],
    ) {
        Ok(0) => err_json(StatusCode::NOT_FOUND, "分组不存在"),
        Ok(_) => {
            audit_log(&st, &ci.0, "admin", "admin", "重命名分组", &name, &format!("id={id}"));
            Json(json!({ "ok": true, "id": id, "name": name })).into_response()
        }
        Err(e) if e.to_string().contains("UNIQUE") => {
            err_json(StatusCode::CONFLICT, "分组名已存在")
        }
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, &format!("重命名失败: {e}")),
    }
}

async fn admin_group_delete(
    State(st): State<AppState>,
    Extension(ci): Extension<ClientIp>,
    Path(id): Path<i64>,
) -> Response {
    let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
    let gname: Option<String> = db
        .query_row("SELECT name FROM groups WHERE id=?1", params![id], |r| r.get(0))
        .ok();
    let _ = db.execute(
        "UPDATE videos SET group_id=NULL WHERE group_id=?1",
        params![id],
    );
    let _ = db.execute("DELETE FROM user_groups WHERE group_id=?1", params![id]);
    let _ = db.execute("DELETE FROM storage_allocations WHERE group_id=?1", params![id]);
    match db.execute("DELETE FROM groups WHERE id=?1", params![id]) {
        Ok(0) => err_json(StatusCode::NOT_FOUND, "分组不存在"),
        Ok(_) => {
            if let Some(g) = &gname {
                audit_log(&st, &ci.0, "admin", "admin", "删除分组", g, "组内视频转未分组，授权与追加记录清除");
            }
            Json(json!({ "ok": true })).into_response()
        }
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, &format!("删除失败: {e}")),
    }
}

#[derive(Deserialize)]
struct AssignBody {
    video_ids: Vec<String>,
    group_id: Option<i64>,
}

async fn admin_assign(
    State(st): State<AppState>,
    Extension(ci): Extension<ClientIp>,
    Json(b): Json<AssignBody>,
) -> Response {
    let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(gid) = b.group_id {
        let exists: bool = db
            .query_row("SELECT 1 FROM groups WHERE id=?1", params![gid], |_| Ok(true))
            .unwrap_or(false);
        if !exists {
            return err_json(StatusCode::NOT_FOUND, "分组不存在");
        }
    }
    let mut n = 0usize;
    for id in &b.video_ids {
        if let Ok(c) = db.execute(
            "UPDATE videos SET group_id=?2 WHERE id=?1",
            params![id, b.group_id],
        ) {
            n += c;
        }
    }
    let gname = match b.group_id {
        Some(g) => db
            .query_row("SELECT name FROM groups WHERE id=?1", params![g], |r| r.get::<_, String>(0))
            .unwrap_or_else(|_| format!("分组{g}")),
        None => "未分组".into(),
    };
    audit_log(&st, &ci.0, "admin", "admin", "批量设置分组", &gname, &format!("{} 个视频 → {gname}", n));
    Json(json!({ "ok": true, "updated": n })).into_response()
}

#[derive(Deserialize)]
struct VideoGroupBody {
    group_id: Option<i64>,
}

// 更改单个视频所属分组（管理员；记录「更改视频分组」审计）
async fn admin_video_group(
    State(st): State<AppState>,
    Extension(ci): Extension<ClientIp>,
    Path(id): Path<String>,
    Json(b): Json<VideoGroupBody>,
) -> Response {
    let (vtitle, changed, gid, gname, old_name) = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let row: Option<(String, Option<i64>)> = db
            .query_row(
                "SELECT title, group_id FROM videos WHERE id=?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .ok();
        let (vtitle, old_gid) = match row {
            Some(x) => x,
            None => return err_json(StatusCode::NOT_FOUND, "视频不存在"),
        };
        if let Some(gid) = b.group_id {
            let exists: bool = db
                .query_row("SELECT 1 FROM groups WHERE id=?1", params![gid], |_| Ok(true))
                .unwrap_or(false);
            if !exists {
                return err_json(StatusCode::NOT_FOUND, "分组不存在");
            }
        }
        let gname = match b.group_id {
            Some(g) => db
                .query_row("SELECT name FROM groups WHERE id=?1", params![g], |r| r.get::<_, String>(0))
                .unwrap_or_else(|_| format!("分组{g}")),
            None => "未分组".into(),
        };
        let old_name = match old_gid {
            Some(g) => db
                .query_row("SELECT name FROM groups WHERE id=?1", params![g], |r| r.get::<_, String>(0))
                .unwrap_or_else(|_| format!("分组{g}")),
            None => "未分组".into(),
        };
        let changed = old_gid != b.group_id;
        if changed {
            let _ = db.execute("UPDATE videos SET group_id=?2 WHERE id=?1", params![id, b.group_id]);
        }
        (vtitle, changed, b.group_id, gname, old_name)
    };
    if !changed {
        return Json(json!({ "ok": true, "updated": 0, "unchanged": true, "group_id": gid, "group_name": gname }))
            .into_response();
    }
    audit_log(
        &st,
        &ci.0,
        "admin",
        "admin",
        "更改视频分组",
        &vtitle,
        &format!("「{old_name}」→「{gname}」· {id}"),
    );
    Json(json!({ "ok": true, "updated": 1, "video": vtitle, "group_id": gid, "group_name": gname }))
        .into_response()
}

#[derive(Deserialize)]
struct VideoCopyBody {
    group_id: i64,
}

// 复制视频到其他分组：在目标分组生成一份新文件（不移动原文件），按目标分组上限校验（不做自动覆盖）
async fn admin_video_copy(
    State(st): State<AppState>,
    Extension(ci): Extension<ClientIp>,
    Path(id): Path<String>,
    Json(b): Json<VideoCopyBody>,
) -> Response {
    let src: Option<(String, String, i64, Option<i64>)> = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        db.query_row(
            "SELECT path, title, size, group_id FROM videos WHERE id=?1",
            params![id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .ok()
    };
    let (src_path, vtitle, vsize, src_gid) = match src {
        Some(x) => x,
        None => return err_json(StatusCode::NOT_FOUND, "视频不存在"),
    };
    if src_path.starts_with("s3://") {
        return err_json(StatusCode::BAD_REQUEST, "对象存储视频不支持复制到其他分组（直接引用对象存储中的对象）");
    }
    if src_gid == Some(b.group_id) {
        return err_json(StatusCode::BAD_REQUEST, "目标分组与当前分组相同，无需复制");
    }
    let (gname, quota, used): (String, i64, i64) = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let g: Option<(String, i64)> = db
            .query_row(
                "SELECT name, quota_bytes FROM groups WHERE id=?1",
                params![b.group_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .ok();
        match g {
            Some((n, q)) => {
                let u: i64 = db
                    .query_row(
                        "SELECT COALESCE(SUM(size), 0) FROM videos WHERE group_id=?1",
                        params![b.group_id],
                        |r| r.get(0),
                    )
                    .unwrap_or(0);
                (n, q, u)
            }
            None => return err_json(StatusCode::NOT_FOUND, "目标分组不存在"),
        }
    };
    if quota > 0 && used + vsize > quota {
        return err_json(
            StatusCode::BAD_REQUEST,
            &format!(
                "目标分组「{gname}」资源不足（已用 {} / 上限 {}，本次 {}）；请先增加资源或删除该组视频后再复制",
                fmt_bytes(used),
                fmt_bytes(quota),
                fmt_bytes(vsize)
            ),
        );
    }
    if !FsPath::new(&src_path).is_file() {
        return err_json(StatusCode::NOT_FOUND, "源视频文件不存在");
    }
    let root = match st.cfg.media.first() {
        Some(r) => r.clone(),
        None => return err_json(StatusCode::INTERNAL_SERVER_ERROR, "未配置媒体目录"),
    };
    let multi = st.cfg.media.len() > 1;
    let root_name = root
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "media".into());
    // 目标分组有扩容存储块时优先落到剩余空间最大的块目录（与上传一致）
    let (block_id, dest_dir): (Option<i64>, PathBuf) = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        match pick_block_for(&db, b.group_id, vsize) {
            Some((bid, p)) => (Some(bid), PathBuf::from(p)),
            None => (None, root.clone()),
        }
    };
    let fname = FsPath::new(&src_path)
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| format!("{vtitle}.mp4"));
    let src2 = src_path.clone();
    let dest2 = dest_dir.clone();
    let fname2 = fname.clone();
    let copied = tokio::task::spawn_blocking(move || -> Result<(String, u64), String> {
        let _ = fs::create_dir_all(&dest2);
        let (tname, tpath) = unique_target(&dest2, &fname2);
        match fs::copy(&src2, &tpath) {
            Ok(n) => Ok((tname, n)),
            Err(e) => {
                let _ = fs::remove_file(&tpath);
                Err(format!("{e}"))
            }
        }
    })
    .await;
    let (tname, nbytes) = match copied {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => return err_json(StatusCode::INTERNAL_SERVER_ERROR, &format!("复制文件失败：{e}")),
        Err(e) => return err_json(StatusCode::INTERNAL_SERVER_ERROR, &format!("复制任务异常：{e}")),
    };
    // 扫描入库（探测时长/分辨率并生成缩略图），再归属到目标分组
    let st2 = st.clone();
    match tokio::task::spawn_blocking(move || do_scan(&st2)).await {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => return err_json(StatusCode::INTERNAL_SERVER_ERROR, &format!("扫描入库失败: {e}")),
        Err(e) => return err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
    auto_enqueue_variants(&st).await;
    let rel = match block_id {
        Some(bid) => format!("blk-{bid}/{tname}"),
        None => {
            if multi {
                format!("{root_name}/{tname}")
            } else {
                tname.clone()
            }
        }
    };
    let new_id = video_id(&rel);
    {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let _ = db.execute(
            "UPDATE videos SET group_id=?2 WHERE id=?1",
            params![new_id, b.group_id],
        );
    }
    audit_log(
        &st,
        &ci.0,
        "admin",
        "admin",
        "复制视频到分组",
        &vtitle,
        &format!("{vtitle} → 「{gname}」· 新文件 {rel}（{}）", fmt_bytes(nbytes as i64)),
    );
    Json(json!({
        "ok": true,
        "video": { "id": new_id, "title": video_title(&tname), "rel": rel, "group_id": b.group_id },
        "group_name": gname,
    }))
    .into_response()
}

// ───────────── 视频清晰度（分辨率）版本：后台 ffmpeg 转码 ─────────────

// 可生成的清晰度：短边降至 1080/720/480/360P（仅生成比源明显更低的档位）
fn variant_targets(w: i64, h: i64) -> Vec<(i64, i64, i64)> {
    if w <= 0 || h <= 0 {
        return Vec::new();
    }
    let short = w.min(h);
    let mut out = Vec::new();
    for q in [1080i64, 720, 480, 360] {
        if q + 60 <= short {
            let factor = q as f64 / short as f64;
            let tw = (((w as f64 * factor) / 2.0).round() as i64).max(2) * 2;
            let th = (((h as f64 * factor) / 2.0).round() as i64).max(2) * 2;
            out.push((q, tw, th));
        }
    }
    out
}

// ───────────── 转码编码器（自动探测硬编：NVENC / QSV，回退 libx264）─────────────

const TRANSCODE_ENCODER_OPTIONS: [&str; 4] = ["auto", "libx264", "nvenc", "qsv"];

/// 探测 ffmpeg 编译包含的 H.264 编码器（不实际压测硬件；运行期硬编失败自动回退 libx264）
fn detect_transcode_encoders(ffmpeg: &str) -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(o) = std::process::Command::new(ffmpeg)
        .args(["-hide_banner", "-encoders"])
        .output()
    {
        let s = String::from_utf8_lossy(&o.stdout);
        if s.contains("libx264") {
            out.push("libx264".to_string());
        }
        if s.contains("h264_nvenc") {
            out.push("nvenc".to_string());
        }
        if s.contains("h264_qsv") {
            out.push("qsv".to_string());
        }
    }
    out
}

fn transcode_encoder_setting(db: &Connection) -> String {
    let e = setting_get(db, "transcode_encoder").unwrap_or_else(|| "auto".into());
    if TRANSCODE_ENCODER_OPTIONS.contains(&e.as_str()) {
        e
    } else {
        "auto".into()
    }
}

/// 解析实际使用的编码器：auto 优先 nvenc → qsv → libx264；显式指定值原样使用（失败时任务内自动回退 libx264）
fn resolve_transcode_encoder(st: &AppState, setting: &str) -> String {
    if matches!(setting, "libx264" | "nvenc" | "qsv") {
        return setting.to_string();
    }
    for pref in ["nvenc", "qsv", "libx264"] {
        if st.encoders.iter().any(|e| e == pref) {
            return pref.to_string();
        }
    }
    "libx264".to_string()
}

/// 转码生成一个较低清晰度的 MP4（H.264 + AAC，faststart）；支持进度回调与取消（取消返回 Err("已取消")）
fn make_variant(
    ffmpeg: &str,
    encoder: &str,
    src: &FsPath,
    out: &FsPath,
    tw: i64,
    th: i64,
    dur: Option<f64>,
    cancel: &std::sync::atomic::AtomicBool,
    on_progress: &dyn Fn(u8),
) -> Result<i64, String> {
    use std::io::{BufRead, BufReader, Read};
    use std::process::Stdio;
    if let Some(dir) = out.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let stem = out
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "v".into());
    let tmp = out.with_file_name(format!("{stem}.part.mp4"));
    let vf = format!("scale={tw}:{th}:flags=bicubic");
    let mut cmd = std::process::Command::new(ffmpeg);
    cmd.args(["-y", "-v", "error", "-i"])
        .arg(src)
        .args(["-vf", &vf]);
    match encoder {
        "nvenc" => {
            cmd.args(["-c:v", "h264_nvenc", "-preset", "p4", "-cq", "26", "-b:v", "0"]);
        }
        "qsv" => {
            cmd.args(["-c:v", "h264_qsv", "-preset", "veryfast", "-global_quality", "26"]);
        }
        _ => {
            cmd.args(["-c:v", "libx264", "-preset", "veryfast", "-crf", "24"]);
        }
    }
    cmd.args(["-c:a", "aac", "-b:a", "128k", "-ac", "2"])
        .args(["-movflags", "+faststart", "-max_muxing_queue_size", "2048"])
        .args(["-progress", "pipe:1", "-nostats"])
        .arg(&tmp)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| format!("无法执行 ffmpeg: {e}"))?;
    let stderr = child.stderr.take();
    let err_handle = std::thread::spawn(move || {
        let mut buf = String::new();
        if let Some(mut e) = stderr {
            let mut s = String::new();
            let _ = e.read_to_string(&mut s);
            buf = s;
        }
        buf
    });
    let mut last_emit: i64 = -1;
    let mut cancelled = false;
    if let Some(stdout) = child.stdout.take() {
        let reader = BufReader::new(stdout);
        for line in reader.lines().map_while(Result::ok) {
            if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                cancelled = true;
                let _ = child.kill();
                break;
            }
            if let Some(v) = line.trim().strip_prefix("out_time_us=") {
                if let (Ok(us), Some(d)) = (v.parse::<i64>(), dur) {
                    if d > 0.05 {
                        let pct = ((us as f64 / 1_000_000.0) / d * 100.0).min(99.0) as u8;
                        if pct as i64 != last_emit {
                            last_emit = pct as i64;
                            on_progress(pct);
                        }
                    }
                }
            }
        }
    }
    let status = child.wait();
    let err_text = err_handle.join().unwrap_or_default();
    if cancelled {
        let _ = fs::remove_file(&tmp);
        return Err("已取消".into());
    }
    match status {
        Ok(s) if s.success() => {
            let size = fs::metadata(&tmp).map(|m| m.len() as i64).unwrap_or(0);
            if size <= 0 {
                let _ = fs::remove_file(&tmp);
                return Err("输出文件为空".into());
            }
            match fs::rename(&tmp, out) {
                Ok(_) => {
                    on_progress(100);
                    Ok(size)
                }
                Err(e) => {
                    let _ = fs::remove_file(&tmp);
                    Err(format!("保存失败: {e}"))
                }
            }
        }
        Ok(s) => {
            let _ = fs::remove_file(&tmp);
            let e = err_text.trim();
            Err(if e.is_empty() {
                format!("ffmpeg 退出码 {}", s.code().unwrap_or(-1))
            } else {
                e.chars().take(200).collect::<String>()
            })
        }
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            Err(format!("等待 ffmpeg 失败: {e}"))
        }
    }
}

fn variant_cancel_key(vid: &str, q: i64) -> String {
    format!("{vid}:{q}")
}

/// 把已写入表（status=generating）的转码项提交到全局串行队列执行（同一时间 1 个 ffmpeg 任务）
fn start_variant_jobs(st: AppState, vid: String, dur: Option<f64>, queued: Vec<(i64, i64, i64, String)>) {
    if queued.is_empty() {
        return;
    }
    tokio::spawn(async move {
        for (q, tw, th, out) in queued {
            let _permit = match st.variant_sem.acquire().await {
                Ok(p) => p,
                Err(_) => break,
            };
            // 排队期间已被删除/取消（行已不存在或状态已变）：跳过
            let still: bool = {
                let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
                db.query_row(
                    "SELECT 1 FROM video_variants WHERE video_id=?1 AND quality=?2 AND status='generating'",
                    params![vid, q],
                    |_| Ok(true),
                )
                .unwrap_or(false)
            };
            if !still {
                continue;
            }
            let flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
            {
                let mut m = st.transcode_cancel.lock().unwrap_or_else(|p| p.into_inner());
                m.insert(variant_cancel_key(&vid, q), flag.clone());
            }
            let src: String = {
                let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
                db.query_row("SELECT path FROM videos WHERE id=?1", params![vid], |r| r.get::<_, String>(0))
                    .unwrap_or_default()
            };
            let st3 = st.clone();
            let vid2 = vid.clone();
            let out2 = out.clone();
            let flag2 = flag.clone();
            let r = tokio::task::spawn_blocking(move || {
                let ff = st3.cfg.ffmpeg.clone();
                let cb = |p: u8| {
                    let db = st3.db.lock().unwrap_or_else(|x| x.into_inner());
                    let _ = db.execute(
                        "UPDATE video_variants SET progress=?3 WHERE video_id=?1 AND quality=?2",
                        params![vid2, q, p as i64],
                    );
                };
                let enc_setting = {
                    let db = st3.db.lock().unwrap_or_else(|x| x.into_inner());
                    transcode_encoder_setting(&db)
                };
                let enc = resolve_transcode_encoder(&st3, &enc_setting);
                let mut r = make_variant(&ff, &enc, FsPath::new(&src), FsPath::new(&out2), tw, th, dur, &flag2, &cb);
                // 硬编运行期失败（无 GPU / 驱动缺失 / 编码器不支持）自动回退 libx264 重试一次
                if enc != "libx264" {
                    if let Err(ref e) = r {
                        if e != "已取消" {
                            r = make_variant(&ff, "libx264", FsPath::new(&src), FsPath::new(&out2), tw, th, dur, &flag2, &cb);
                        }
                    }
                }
                r
            })
            .await;
            {
                let mut m = st.transcode_cancel.lock().unwrap_or_else(|p| p.into_inner());
                m.remove(&variant_cancel_key(&vid, q));
            }
            let (status, size, err) = match r {
                Ok(Ok(size)) => ("ready", size, String::new()),
                Ok(Err(e)) if e == "已取消" => continue,
                Ok(Err(e)) => ("error", 0, e),
                Err(e) => ("error", 0, format!("任务异常: {e}")),
            };
            let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
            let _ = db.execute(
                "UPDATE video_variants SET status=?3, size=?4, error=?5, progress=100 WHERE video_id=?1 AND quality=?2",
                params![vid, q, status, size, err],
            );
        }
    });
}

/// 自动转码：设置 auto_variants=1 时，为尚无任何清晰度版本、且存在可降档目标的新扫描/上传视频入队
async fn auto_enqueue_variants(st: &AppState) {
    let on = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        setting_get(&db, "auto_variants").map(|v| v == "1").unwrap_or(false)
    };
    if !on || !st.ffmpeg_ok {
        return;
    }
    let list: Vec<(String, String, String, i64, i64, Option<f64>)> = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let mut v = Vec::new();
        if let Ok(mut stmt) = db.prepare(
            "SELECT id, title, path, COALESCE(width,0), COALESCE(height,0), duration FROM videos
             WHERE probed=1 AND width IS NOT NULL AND height IS NOT NULL AND path NOT LIKE 's3://%'
               AND id NOT IN (SELECT DISTINCT video_id FROM video_variants) ORDER BY id",
        ) {
            if let Ok(iter) = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, Option<f64>>(5)?,
                ))
            }) {
                for x in iter.flatten() {
                    v.push(x);
                }
            }
        }
        v
    };
    for (vid, vtitle, path, w, h, dur) in list {
        let targets = variant_targets(w, h);
        if targets.is_empty() || !FsPath::new(&path).is_file() {
            continue;
        }
        let dir = st.cfg.data.join("variants").join(&vid);
        let mut queued = Vec::new();
        {
            let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
            for (q, tw, th) in &targets {
                let out_s = dir.join(format!("{q}.mp4")).to_string_lossy().to_string();
                if db
                    .execute(
                        "INSERT OR IGNORE INTO video_variants(video_id, quality, width, height, path, size, status, error, created_at, progress) VALUES(?1,?2,?3,?4,?5,0,'generating','',?6,0)",
                        params![vid, q, tw, th, out_s, now_secs()],
                    )
                    .unwrap_or(0)
                    > 0
                {
                    queued.push((*q, *tw, *th, out_s));
                }
            }
        }
        if !queued.is_empty() {
            let labels: Vec<String> = queued.iter().map(|t| format!("{}P", t.0)).collect();
            audit_log(
                st,
                "",
                "system",
                "system",
                "生成清晰度版本",
                &vtitle,
                &format!("自动转码 {} · {vid}", labels.join(" / ")),
            );
            start_variant_jobs(st.clone(), vid.clone(), dur, queued);
        }
    }
}

fn purge_variants(st: &AppState, id: &str) {
    {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let _ = db.execute("DELETE FROM video_variants WHERE video_id=?1", params![id]);
    }
    let _ = fs::remove_dir_all(st.cfg.data.join("variants").join(id));
}

#[derive(Deserialize, Default)]
struct GenVariantsBody {
    #[serde(default)]
    qualities: Option<Vec<i64>>,
    #[serde(default)]
    compat: bool,
}

/// 计算要入队的转码项并写入 video_variants（status=generating）；qualities=None 表示全部可降档目标
fn plan_variants(
    db: &Connection,
    vid: &str,
    dir: &FsPath,
    w: i64,
    h: i64,
    qualities: Option<&[i64]>,
    compat: bool,
) -> Result<Vec<(i64, i64, i64, String)>, String> {
    let targets = variant_targets(w, h);
    let mut plan: Vec<(i64, i64, i64)> = Vec::new();
    if compat {
        let short = w.min(h).max(2);
        plan.push((short, w.max(2), h.max(2)));
    }
    match qualities {
        Some(qs) => {
            for q in qs {
                match targets.iter().find(|t| t.0 == *q) {
                    Some(t) => plan.push(*t),
                    None => {
                        return Err(format!(
                            "不支持的清晰度档位 {q}P（可用：{}）",
                            if targets.is_empty() {
                                "无".to_string()
                            } else {
                                targets.iter().map(|t| format!("{}P", t.0)).collect::<Vec<_>>().join(" / ")
                            }
                        ))
                    }
                }
            }
        }
        None => {
            // 仅传 compat=true 时默认只生成兼容 MP4（不附带降档）；要同时降档可另传 qualities 数组
            if !compat {
                plan.extend(targets.iter().cloned());
            }
        }
    }
    let mut queued = Vec::new();
    for (q, tw, th) in plan {
        let existing: Option<String> = db
            .query_row(
                "SELECT status FROM video_variants WHERE video_id=?1 AND quality=?2",
                params![vid, q],
                |r| r.get(0),
            )
            .ok();
        let out = dir.join(format!("{q}.mp4"));
        if existing.as_deref() == Some("ready") && out.is_file() {
            continue;
        }
        if existing.as_deref() == Some("generating") {
            continue;
        }
        let out_s = out.to_string_lossy().to_string();
        if existing.is_some() {
            let _ = db.execute(
                "UPDATE video_variants SET width=?3, height=?4, path=?5, size=0, status='generating', error='', progress=0, created_at=?6 WHERE video_id=?1 AND quality=?2",
                params![vid, q, tw, th, out_s, now_secs()],
            );
        } else {
            let _ = db.execute(
                "INSERT INTO video_variants(video_id, quality, width, height, path, size, status, error, created_at, progress) VALUES(?1,?2,?3,?4,?5,0,'generating','',?6,0)",
                params![vid, q, tw, th, out_s, now_secs()],
            );
        }
        queued.push((q, tw, th, out_s));
    }
    Ok(queued)
}

// 触发后台转码生成清晰度版本（管理员）：支持指定档位 / 兼容 MP4（原画 H.264+AAC）
async fn admin_video_variants_generate(
    State(st): State<AppState>,
    Extension(ci): Extension<ClientIp>,
    Path(id): Path<String>,
    Json(b): Json<GenVariantsBody>,
) -> Response {
    let row: Option<(String, String, i64, i64, Option<f64>)> = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        db.query_row(
            "SELECT path, title, COALESCE(width,0), COALESCE(height,0), duration FROM videos WHERE id=?1",
            params![id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .ok()
    };
    let (path, vtitle, w, h, dur) = match row {
        Some(x) => x,
        None => return err_json(StatusCode::NOT_FOUND, "视频不存在"),
    };
    if path.starts_with("s3://") {
        return err_json(StatusCode::BAD_REQUEST, "对象存储视频不支持在线转码清晰度");
    }
    if !st.ffmpeg_ok {
        return err_json(StatusCode::SERVICE_UNAVAILABLE, "ffmpeg 不可用，无法生成清晰度版本");
    }
    if w <= 0 || h <= 0 {
        return err_json(StatusCode::BAD_REQUEST, "缺少视频分辨率信息，请先重新扫描探测");
    }
    if !FsPath::new(&path).is_file() {
        return err_json(StatusCode::NOT_FOUND, "视频文件不存在，请重新扫描");
    }
    if !b.compat && b.qualities.is_none() && variant_targets(w, h).is_empty() {
        return err_json(
            StatusCode::BAD_REQUEST,
            &format!("该视频分辨率较低（{w}×{h}，短边不足 420），无法再生成更低清晰度版本"),
        );
    }
    let dir = st.cfg.data.join("variants").join(&id);
    let queued = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        match plan_variants(&db, &id, &dir, w, h, b.qualities.as_deref(), b.compat) {
            Ok(q) => q,
            Err(e) => return err_json(StatusCode::BAD_REQUEST, &e),
        }
    };
    if queued.is_empty() {
        let labels: Vec<i64> = if b.compat {
            vec![w.min(h)]
        } else if let Some(qs) = &b.qualities {
            qs.clone()
        } else {
            variant_targets(w, h).iter().map(|t| t.0).collect()
        };
        return Json(json!({ "ok": true, "already": true, "targets": labels })).into_response();
    }
    let labels: Vec<String> = queued
        .iter()
        .map(|t| {
            if b.compat && t.0 == w.min(h) {
                format!("兼容MP4({}×{})", t.1, t.2)
            } else {
                format!("{}P", t.0)
            }
        })
        .collect();
    audit_log(
        &st,
        &ci.0,
        "admin",
        "admin",
        "生成清晰度版本",
        &vtitle,
        &format!("后台转码生成 {} · {id}", labels.join(" / ")),
    );
    start_variant_jobs(st.clone(), id.clone(), dur, queued.clone());
    Json(json!({ "ok": true, "queued": true, "targets": queued.iter().map(|t| t.0).collect::<Vec<_>>() })).into_response()
}

// 批量生成清晰度：为尚无任何清晰度版本的本地视频（有可降档目标）入队转码
async fn admin_video_variants_all(
    State(st): State<AppState>,
    Extension(ci): Extension<ClientIp>,
) -> Response {
    if !st.ffmpeg_ok {
        return err_json(StatusCode::SERVICE_UNAVAILABLE, "ffmpeg 不可用，无法生成清晰度版本");
    }
    let list: Vec<(String, String, String, i64, i64, Option<f64>)> = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let mut v = Vec::new();
        if let Ok(mut stmt) = db.prepare(
            "SELECT id, title, path, COALESCE(width,0), COALESCE(height,0), duration FROM videos
             WHERE width IS NOT NULL AND height IS NOT NULL AND path NOT LIKE 's3://%'
               AND id NOT IN (SELECT DISTINCT video_id FROM video_variants) ORDER BY id",
        ) {
            if let Ok(iter) = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, Option<f64>>(5)?,
                ))
            }) {
                for x in iter.flatten() {
                    v.push(x);
                }
            }
        }
        v
    };
    let mut total = 0usize;
    let mut names: Vec<String> = Vec::new();
    for (vid, vtitle, path, w, h, dur) in list {
        if variant_targets(w, h).is_empty() || !FsPath::new(&path).is_file() {
            continue;
        }
        let dir = st.cfg.data.join("variants").join(&vid);
        let queued = {
            let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
            plan_variants(&db, &vid, &dir, w, h, None, false).unwrap_or_default()
        };
        if queued.is_empty() {
            continue;
        }
        total += 1;
        names.push(vtitle.clone());
        start_variant_jobs(st.clone(), vid, dur, queued);
    }
    if total > 0 {
        audit_log(
            &st,
            &ci.0,
            "admin",
            "admin",
            "批量生成清晰度",
            "",
            &format!(
                "{total} 个视频入队转码：{}",
                names.join("、").chars().take(200).collect::<String>()
            ),
        );
    }
    Json(json!({ "ok": true, "total": total })).into_response()
}

// 删除清晰度版本：先取消正在进行的转码任务，再清理记录与缓存目录
async fn admin_video_variants_delete(
    State(st): State<AppState>,
    Extension(ci): Extension<ClientIp>,
    Path(id): Path<String>,
) -> Response {
    let title: Option<String> = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        db.query_row("SELECT title FROM videos WHERE id=?1", params![id], |r| r.get(0)).ok()
    };
    let title = match title {
        Some(t) => t,
        None => return err_json(StatusCode::NOT_FOUND, "视频不存在"),
    };
    let n: i64 = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        db.query_row("SELECT COUNT(*) FROM video_variants WHERE video_id=?1", params![id], |r| r.get(0))
            .unwrap_or(0)
    };
    {
        let m = st.transcode_cancel.lock().unwrap_or_else(|p| p.into_inner());
        let prefix = format!("{id}:");
        for (k, f) in m.iter() {
            if k.starts_with(&prefix) {
                f.store(true, std::sync::atomic::Ordering::Relaxed);
            }
        }
    }
    purge_variants(&st, &id);
    audit_log(&st, &ci.0, "admin", "admin", "删除清晰度版本", &title, &format!("删除 {n} 个清晰度版本 · {id}"));
    Json(json!({ "ok": true, "deleted": n })).into_response()
}

fn pct_encode_filename(s: &str) -> String {
    let mut out = String::new();
    for &b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

// 管理员下载视频原始文件（附件形式，保留原名；仅管理员，Cookie 或 Bearer 均可）
async fn admin_video_download(
    State(st): State<AppState>,
    Extension(actor): Extension<Actor>,
    Extension(ci): Extension<ClientIp>,
    Path(id): Path<String>,
) -> Response {
    let row: Option<(String, String, String, Option<i64>)> = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        db.query_row(
            "SELECT path, title, rel, group_id FROM videos WHERE id=?1",
            params![id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .ok()
    };
    let (path, vtitle, vrel, gid) = match row {
        Some(x) => x,
        None => return err_json(StatusCode::NOT_FOUND, "视频不存在"),
    };
    // 下载权限：管理员始终可下；普通用户需管理员开通（申请审核通过）且对视频所属分组有查看权限
    let can_dl = match &actor {
        Actor::Admin => true,
        Actor::User { id: uid, .. } => {
            let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
            db.query_row("SELECT can_download FROM users WHERE id=?1", params![uid], |r| r.get::<_, i64>(0))
                .unwrap_or(0)
                != 0
        }
    };
    if !can_dl {
        return err_json(
            StatusCode::FORBIDDEN,
            "无下载权限，请在「消息中心」申请，管理员审核通过后可下载",
        );
    }
    if !can_view_video(&st, &actor, gid) {
        return err_json(StatusCode::NOT_FOUND, "视频不存在");
    }
    let is_remote = path.starts_with("s3://");
    let fname = if is_remote {
        path.rsplit('/').next().unwrap_or("video.mp4").to_string()
    } else {
        FsPath::new(&path)
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| format!("{vtitle}.mp4"))
    };
    let ext = FsPath::new(&fname)
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let size: u64;
    let body_stream: Body;
    if is_remote {
        let (sid, key) = match parse_s3_path(&path) {
            Some(x) => x,
            None => return err_json(StatusCode::NOT_FOUND, "无效的对象路径"),
        };
        let (cfg_opt, sz) = {
            let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
            let cfg = source_row_by_id(&db, sid).and_then(|s| s3_cfg_from(&s.config));
            let sz: i64 = db
                .query_row("SELECT COALESCE(size, 0) FROM videos WHERE id=?1", params![id], |r| r.get(0))
                .unwrap_or(0);
            (cfg, sz)
        };
        let cfg = match cfg_opt {
            Some(c) => c,
            None => return err_json(StatusCode::NOT_FOUND, "对象存储源不存在或配置不完整"),
        };
        let code = {
            let c2 = cfg.clone();
            let k2 = key.clone();
            tokio::task::spawn_blocking(move || s3_head_status(&c2, &k2))
                .await
                .unwrap_or(0)
        };
        if code != 200 {
            return err_json(StatusCode::NOT_FOUND, "对象存储中未找到该视频对象（或对象存储不可用）");
        }
        size = sz.max(0) as u64;
        let mut cmd = s3_get_command(&cfg, &key, None);
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => return err_json(StatusCode::INTERNAL_SERVER_ERROR, &format!("无法启动对象存储读取进程: {e}")),
        };
        let stdout = match child.stdout.take() {
            Some(s) => s,
            None => return err_json(StatusCode::INTERNAL_SERVER_ERROR, "对象存储读取进程无输出"),
        };
        tokio::spawn(async move {
            let _ = child.wait().await;
        });
        body_stream = Body::from_stream(ReaderStream::with_capacity(stdout, 128 * 1024));
    } else {
        let meta = match tokio::fs::metadata(&path).await {
            Ok(m) if m.is_file() => m,
            _ => return err_json(StatusCode::NOT_FOUND, "视频文件不存在"),
        };
        size = meta.len();
        let file = match tokio::fs::File::open(&path).await {
            Ok(f) => f,
            Err(_) => return err_json(StatusCode::NOT_FOUND, "无法打开视频文件"),
        };
        body_stream = Body::from_stream(ReaderStream::with_capacity(file, 256 * 1024));
    }
    // Content-Disposition：ASCII 回退名 + RFC 5987 UTF-8 原名（中文文件名不乱码）
    let ascii_fallback: String = vtitle
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let fallback_name = format!(
        "{}.{}",
        if ascii_fallback.trim_matches('_').is_empty() { "video" } else { &ascii_fallback },
        if ext.is_empty() { "mp4" } else { &ext }
    );
    let disp = format!(
        "attachment; filename=\"{}\"; filename*=UTF-8''{}",
        fallback_name,
        pct_encode_filename(&fname)
    );
    let (uname, role) = actor_name_role(&actor);
    audit_log(
        &st,
        &ci.0,
        &uname,
        role,
        "下载视频",
        &vtitle,
        &format!("{vrel}（{}）", fmt_bytes(size as i64)),
    );
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, mime_for(&ext))
        .header(header::CONTENT_DISPOSITION, disp)
        .header(header::CONTENT_LENGTH, size.to_string())
        .header(header::CACHE_CONTROL, "no-store")
        .header("X-Content-Type-Options", "nosniff")
        .body(body_stream)
        .unwrap()
}

// 删除视频：管理员可删任意视频；普通用户需对视频所属分组有「管理」权限
async fn delete_video(
    State(st): State<AppState>,
    Extension(actor): Extension<Actor>,
    Extension(ci): Extension<ClientIp>,
    Path(id): Path<String>,
) -> Response {
    let row: Option<(String, Option<i64>, String, String)> = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        db.query_row(
            "SELECT path, group_id, title, rel FROM videos WHERE id=?1",
            params![id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .ok()
    };
    let (_path, gid, vtitle, vrel) = match row {
        Some(p) => p,
        None => return err_json(StatusCode::NOT_FOUND, "视频不存在"),
    };
    let (uname, role) = actor_name_role(&actor);
    if actor_group_perms(&st, &actor, gid) & P_MANAGE == 0 {
        audit_log(&st, &ci.0, &uname, role, "删除视频", &vtitle, &format!("被拒：无管理权限 · {id}"));
        return err_json(StatusCode::FORBIDDEN, "没有权限删除该视频");
    }
    // 软删除：移入回收站（文件移到 data/recycle，可在「维护任务 → 回收站」恢复；过期由自动清理彻底删除）
    let st2 = st.clone();
    let id2 = id.clone();
    let by = uname.clone();
    let res = tokio::task::spawn_blocking(move || soft_delete_video(&st2, &id2, &by)).await;
    match res {
        Ok(Ok(info)) => {
            audit_log(&st, &ci.0, &uname, role, "删除视频", &vtitle, &format!("移入回收站 · {id} · {vrel}"));
            Json(json!({ "ok": true, "recycled": true, "recycle_id": info["recycle_id"] })).into_response()
        }
        Ok(Err(e)) => {
            let code = if e.contains("不存在") {
                StatusCode::NOT_FOUND
            } else if e.contains("已在回收站") {
                StatusCode::CONFLICT
            } else {
                StatusCode::INTERNAL_SERVER_ERROR
            };
            err_json(code, &e)
        }
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, &format!("删除失败：{e}")),
    }
}

#[derive(Deserialize)]
struct UploadQuery {
    group_id: Option<i64>,
}

fn sanitize_filename(raw: &str) -> String {
    let base = raw.rsplit(|c| c == '/' || c == '\\').next().unwrap_or("");
    let cleaned: String = base.chars().filter(|c| !c.is_control()).collect();
    cleaned
        .trim()
        .trim_matches('.')
        .chars()
        .take(180)
        .collect::<String>()
}

fn unique_target(dir: &FsPath, name: &str) -> (String, PathBuf) {
    let p = dir.join(name);
    if !p.exists() {
        return (name.to_string(), p);
    }
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) => (s, e),
        None => (name, ""),
    };
    for i in 1..10_000 {
        let cand = if ext.is_empty() {
            format!("{stem}-{i}")
        } else {
            format!("{stem}-{i}.{ext}")
        };
        let q = dir.join(&cand);
        if !q.exists() {
            return (cand, q);
        }
    }
    let cand = format!("{stem}-{}.{}", now_secs(), ext);
    (cand.clone(), dir.join(cand))
}

// 上传完成后待确认的票据（策略=choose 时暂存，等上传者选择要覆盖的对象）
#[derive(Clone)]
struct UploadTicket {
    owner: String,
    group_id: i64,
    temp: String,
    filename: String,
    size: i64,
    created: i64,
}

fn actor_key(actor: &Actor) -> String {
    match actor {
        Actor::Admin => "admin".into(),
        Actor::User { id, .. } => format!("u{id}"),
    }
}

fn fmt_bytes(n: i64) -> String {
    let u = ["B", "KB", "MB", "GB", "TB"];
    let mut x = n as f64;
    let mut i = 0;
    while x >= 1024.0 && i < u.len() - 1 {
        x /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{n} B")
    } else {
        format!("{x:.1} {}", u[i])
    }
}

fn video_title(name: &str) -> String {
    FsPath::new(name)
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| name.to_string())
}

/// 删除视频：磁盘文件、缩略图、清晰度版本、数据库记录（videos/subtitles/progress）
fn purge_video(st: &AppState, id: &str, path: &str) {
    let _ = fs::remove_file(path);
    let _ = fs::remove_file(st.cfg.data.join("thumbs").join(format!("{id}.jpg")));
    purge_variants(st, id);
    let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
    let _ = db.execute("DELETE FROM videos WHERE id=?1", params![id]);
    let _ = db.execute("DELETE FROM subtitles WHERE video_id=?1", params![id]);
    let _ = db.execute("DELETE FROM progress WHERE video_id=?1", params![id]);
    let _ = db.execute("DELETE FROM favorites WHERE video_id=?1", params![id]);
}

// 上传视频：管理员可传任意分组（或未分组）；普通用户需对目标分组有「上传」权限
async fn upload_video(
    State(st): State<AppState>,
    Extension(actor): Extension<Actor>,
    Extension(ci): Extension<ClientIp>,
    Query(q): Query<UploadQuery>,
    mut mp: Multipart,
) -> Response {
    let gid = q.group_id;
    if let Some(g) = gid {
        let exists: bool = {
            let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
            db.query_row("SELECT 1 FROM groups WHERE id=?1", params![g], |_| Ok(true))
                .unwrap_or(false)
        };
        if !exists {
            return err_json(StatusCode::NOT_FOUND, "分组不存在");
        }
    }
    if !actor.is_admin() {
        let (uname, role) = actor_name_role(&actor);
        let g = match gid {
            Some(g) => g,
            None => {
                audit_log(&st, &ci.0, &uname, role, "上传视频", "", "被拒：普通用户上传未指定分组");
                return err_json(StatusCode::FORBIDDEN, "普通用户上传需要指定分组");
            }
        };
        if group_perms(&st, actor.user_id().unwrap_or(0), g) & P_UPLOAD == 0 {
            audit_log(
                &st,
                &ci.0,
                &uname,
                role,
                "上传视频",
                &group_name_of(&st, Some(g)),
                "被拒：没有该分组的上传权限",
            );
            return err_json(StatusCode::FORBIDDEN, "没有该分组的上传权限");
        }
    }
    let root = match st.cfg.media.first() {
        Some(r) => r.clone(),
        None => return err_json(StatusCode::INTERNAL_SERVER_ERROR, "未配置媒体目录"),
    };
    let _ = fs::create_dir_all(&root);
    let multi = st.cfg.media.len() > 1;
    let root_name = root
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "media".into());

    // 分组配额（quota_bytes=0 表示不限）与不足策略
    let (quota, policy): (i64, String) = match gid {
        Some(g) => {
            let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
            db.query_row(
                "SELECT quota_bytes, policy FROM groups WHERE id=?1",
                params![g],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
            )
            .unwrap_or((0, "reject".into()))
        }
        None => (0, "reject".into()),
    };

    let mut saved: Vec<(String, Option<i64>)> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    let mut pending: Vec<Value> = Vec::new();
    let mut evicted: usize = 0;
    let owner = actor_key(&actor);

    loop {
        let mut field = match mp.next_field().await {
            Ok(Some(f)) => f,
            Ok(None) => break,
            Err(e) => return err_json(StatusCode::BAD_REQUEST, &format!("上传数据解析失败: {e}")),
        };
        let raw_name = field.file_name().map(|s| s.to_string()).unwrap_or_default();
        if raw_name.is_empty() {
            continue;
        }
        let fname = sanitize_filename(&raw_name);
        if fname.is_empty() {
            errors.push("非法文件名，已跳过".to_string());
            continue;
        }
        let ext = fname
            .rsplit_once('.')
            .map(|(_, e)| e.to_lowercase())
            .unwrap_or_default();
        if !VIDEO_EXTS.contains(&ext.as_str()) {
            errors.push(format!("{fname}: 不支持的扩展名 .{ext}"));
            continue;
        }
        // 先流式写入隐藏临时文件（以 . 开头，扫描会自动忽略），校验配额后再转正
        let tid = random_token();
        let tid_short: String = tid.chars().take(16).collect();
        let temp = root.join(format!(".vh-upload-{tid_short}.part"));
        let mut file = match tokio::fs::File::create(&temp).await {
            Ok(f) => f,
            Err(e) => {
                errors.push(format!("{fname}: 无法创建文件 {e}"));
                continue;
            }
        };
        let mut ok = true;
        let mut written: i64 = 0;
        loop {
            match field.chunk().await {
                Ok(Some(chunk)) => {
                    written += chunk.len() as i64;
                    if let Err(e) = file.write_all(&chunk).await {
                        ok = false;
                        errors.push(format!("{fname}: 写入失败 {e}"));
                        break;
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    ok = false;
                    errors.push(format!("{fname}: 传输中断 {e}"));
                    break;
                }
            }
        }
        let _ = file.flush().await;
        drop(file);
        if !ok {
            let _ = fs::remove_file(&temp);
            continue;
        }
        let size = fs::metadata(&temp).map(|m| m.len() as i64).unwrap_or(0);
        if written != size {
            eprintln!("[upload] {fname}: chunks_sum={written} meta_size={size}");
        }
        if size == 0 {
            let _ = fs::remove_file(&temp);
            errors.push(format!("{fname}: 文件为空"));
            continue;
        }

        // 分组配额检查与不足策略处理
        if let Some(g) = gid {
            if quota > 0 {
                let used: i64 = {
                    let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
                    db.query_row(
                        "SELECT COALESCE(SUM(size), 0) FROM videos WHERE group_id=?1",
                        params![g],
                        |r| r.get::<_, i64>(0),
                    )
                    .unwrap_or(0)
                };
                if used + size > quota {
                    // 单个文件本身就超过总上限：任何策略都放不下，直接拒绝（不能触发淘汰）
                    if size > quota {
                        let _ = fs::remove_file(&temp);
                        errors.push(format!(
                            "{fname}: 超过分组资源上限（上限 {}，单个文件 {}）",
                            fmt_bytes(quota),
                            fmt_bytes(size)
                        ));
                        continue;
                    }
                    match policy.as_str() {
                        "oldest" => {
                            // 逐个覆盖该分组最久远的视频（按文件时间最早）直至腾出足够空间
                            let mut freed: i64 = 0;
                            loop {
                                let cand: Option<(String, String, i64)> = {
                                    let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
                                    db.query_row(
                                        "SELECT id, path, size FROM videos WHERE group_id=?1
                                         ORDER BY mtime ASC, added_at ASC, id ASC LIMIT 1",
                                        params![g],
                                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                                    )
                                    .ok()
                                };
                                let (vid, vpath, vsize) = match cand {
                                    Some(c) => c,
                                    None => break,
                                };
                                purge_video(&st, &vid, &vpath);
                                freed += vsize;
                                evicted += 1;
                                if used - freed + size <= quota {
                                    break;
                                }
                            }
                            if used - freed + size > quota {
                                let _ = fs::remove_file(&temp);
                                errors.push(format!(
                                    "{fname}: 超过分组资源上限（上限 {}，单个文件 {}）",
                                    fmt_bytes(quota),
                                    fmt_bytes(size)
                                ));
                                continue;
                            }
                        }
                        "choose" => {
                            if size > quota {
                                let _ = fs::remove_file(&temp);
                                errors.push(format!(
                                    "{fname}: 超过分组资源上限（上限 {}，单个文件 {}）",
                                    fmt_bytes(quota),
                                    fmt_bytes(size)
                                ));
                                continue;
                            }
                            // 暂存为待确认票据，由上传者选择要覆盖的对象
                            let candidates: Vec<Value> = {
                                let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
                                let mut v = Vec::new();
                                if let Ok(mut cs) = db.prepare(
                                    "SELECT id, title, size, mtime FROM videos WHERE group_id=?1
                                     ORDER BY mtime ASC, added_at ASC, id ASC",
                                ) {
                                    if let Ok(iter) = cs.query_map(params![g], |r| {
                                        Ok((
                                            r.get::<_, String>(0)?,
                                            r.get::<_, String>(1)?,
                                            r.get::<_, i64>(2)?,
                                            r.get::<_, i64>(3)?,
                                        ))
                                    }) {
                                        for (cid, ctitle, csize, cmtime) in iter.flatten() {
                                            v.push(json!({"id": cid, "title": ctitle, "size": csize, "mtime": cmtime}));
                                        }
                                    }
                                }
                                v
                            };
                            let need_free = used + size - quota;
                            {
                                let mut tk = st.tickets.lock().unwrap_or_else(|p| p.into_inner());
                                let now = now_secs();
                                tk.retain(|_, t| now - t.created < 1800);
                                tk.insert(
                                    tid_short.clone(),
                                    UploadTicket {
                                        owner: owner.clone(),
                                        group_id: g,
                                        temp: temp.to_string_lossy().to_string(),
                                        filename: fname.clone(),
                                        size,
                                        created: now,
                                    },
                                );
                            }
                            pending.push(json!({
                                "ticket": tid_short,
                                "filename": fname,
                                "size": size,
                                "need_free": need_free,
                                "used_bytes": used,
                                "quota_bytes": quota,
                                "candidates": candidates,
                            }));
                            continue;
                        }
                        _ => {
                            // reject：拒绝上传并提示
                            let _ = fs::remove_file(&temp);
                            errors.push(format!(
                                "{fname}: 分组资源不足（已用 {} / 上限 {}，本次 {}，按策略拒绝）",
                                fmt_bytes(used),
                                fmt_bytes(quota),
                                fmt_bytes(size)
                            ));
                            continue;
                        }
                    }
                }
            }
        }

        // 配额校验通过（或无上限）：转正为正式文件名；分组有扩容硬盘块时落到对应块目录
        let block: Option<(i64, String)> = match gid {
            Some(g) => {
                let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
                pick_block_for(&db, g, size)
            }
            None => None,
        };
        let dest_dir = match &block {
            Some((_, p)) => PathBuf::from(p),
            None => root.clone(),
        };
        let (target_name, _stored_path) = match move_file_into(temp.clone(), dest_dir, fname.clone()).await {
            Ok(v) => v,
            Err(e) => {
                errors.push(format!("{fname}: 保存失败 {e}"));
                continue;
            }
        };
        saved.push((target_name, block.map(|b| b.0)));
    }

    if saved.is_empty() {
        {
            let (uname, role) = actor_name_role(&actor);
            let gname = group_name_of(&st, gid);
            let mut det = String::new();
            if !pending.is_empty() {
                det.push_str(&format!("待选择覆盖 {} 个；", pending.len()));
            }
            if !errors.is_empty() {
                det.push_str(&format!("失败：{}", errors.join("；")));
            }
            audit_log(&st, &ci.0, &uname, role, "上传视频", &gname, det.trim_end_matches('；'));
        }
        return Json(json!({
            "ok": errors.is_empty() && pending.is_empty(),
            "uploaded": [],
            "errors": errors,
            "pending": pending,
            "evicted": evicted,
        }))
        .into_response();
    }

    // 落库：增量扫描 + probe，然后设置分组
    let st2 = st.clone();
    match tokio::task::spawn_blocking(move || do_scan(&st2)).await {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => return err_json(StatusCode::INTERNAL_SERVER_ERROR, &format!("扫描入库失败: {e}")),
        Err(e) => return err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
    auto_enqueue_variants(&st).await;
    let mut uploaded: Vec<Value> = Vec::new();
    {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        for (name, bid) in &saved {
            let rel = match bid {
                Some(b) => format!("blk-{b}/{name}"),
                None => {
                    if multi {
                        format!("{root_name}/{name}")
                    } else {
                        name.clone()
                    }
                }
            };
            let id = video_id(&rel);
            if let Some(g) = gid {
                let _ = db.execute(
                    "UPDATE videos SET group_id=?2 WHERE id=?1",
                    params![id, g],
                );
            }
            uploaded.push(json!({ "id": id, "title": video_title(name), "rel": rel, "group_id": gid, "block_id": bid }));
        }
    }
    {
        let (uname, role) = actor_name_role(&actor);
        let gname = group_name_of(&st, gid);
        let names: Vec<String> = saved.iter().map(|(n, _)| n.clone()).collect();
        let mut det = format!("成功上传 {} 个：{}", saved.len(), names.join("、"));
        if evicted > 0 {
            det.push_str(&format!("；按策略覆盖最久远 {} 个", evicted));
        }
        if !pending.is_empty() {
            det.push_str(&format!("；待选择覆盖 {} 个", pending.len()));
        }
        if !errors.is_empty() {
            det.push_str(&format!("；失败：{}", errors.join("；")));
        }
        audit_log(&st, &ci.0, &uname, role, "上传视频", &gname, &det);
    }
    Json(json!({
        "ok": errors.is_empty() && pending.is_empty(),
        "uploaded": uploaded,
        "errors": errors,
        "pending": pending,
        "evicted": evicted,
    }))
    .into_response()
}

#[derive(Deserialize)]
struct ConfirmBody {
    ticket: String,
    #[serde(default)]
    kill_ids: Vec<String>,
}

// 策略=choose：上传者提交要覆盖（删除）的对象列表，腾出空间后完成上传
async fn upload_confirm(
    State(st): State<AppState>,
    Extension(actor): Extension<Actor>,
    Extension(ci): Extension<ClientIp>,
    Json(b): Json<ConfirmBody>,
) -> Response {
    let t: UploadTicket = {
        let tk = st.tickets.lock().unwrap_or_else(|p| p.into_inner());
        match tk.get(&b.ticket) {
            Some(t) if t.owner == actor_key(&actor) && now_secs() - t.created < 1800 => t.clone(),
            _ => return err_json(StatusCode::NOT_FOUND, "上传票据不存在或已过期，请重新上传"),
        }
    };
    if !actor.is_admin() && actor_group_perms(&st, &actor, Some(t.group_id)) & P_UPLOAD == 0 {
        return err_json(StatusCode::FORBIDDEN, "没有该分组的上传权限");
    }
    let quota: i64 = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        db.query_row(
            "SELECT quota_bytes FROM groups WHERE id=?1",
            params![t.group_id],
            |r| r.get::<_, i64>(0),
        )
        .unwrap_or(0)
    };
    let temp = PathBuf::from(&t.temp);
    if !temp.exists() {
        return err_json(StatusCode::NOT_FOUND, "临时文件不存在（票据可能已失效），请重新上传");
    }
    let mut kills: Vec<(String, String, i64)> = Vec::new();
    if quota > 0 {
        let used: i64 = {
            let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
            db.query_row(
                "SELECT COALESCE(SUM(size), 0) FROM videos WHERE group_id=?1",
                params![t.group_id],
                |r| r.get::<_, i64>(0),
            )
            .unwrap_or(0)
        };
        let mut seen: HashSet<String> = HashSet::new();
        let mut freed: i64 = 0;
        for kid in &b.kill_ids {
            if !seen.insert(kid.clone()) {
                continue;
            }
            let row: Option<(String, i64)> = {
                let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
                db.query_row(
                    "SELECT path, size FROM videos WHERE id=?1 AND group_id=?2",
                    params![kid, t.group_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .ok()
            };
            match row {
                Some((p, s)) => {
                    kills.push((kid.clone(), p, s));
                    freed += s;
                }
                None => return err_json(StatusCode::BAD_REQUEST, "所选对象不属于该分组或已不存在"),
            }
        }
        if used - freed + t.size > quota {
            return err_json(
                StatusCode::BAD_REQUEST,
                &format!(
                    "释放空间不足：还需释放 {} 才能上传（已选 {} 个共 {}）",
                    fmt_bytes(used - freed + t.size - quota),
                    kills.len(),
                    fmt_bytes(freed)
                ),
            );
        }
        for (kid, kpath, _) in &kills {
            purge_video(&st, kid, kpath);
        }
    }

    // 转正（分组有扩容硬盘块时落到对应块目录）
    let root = match st.cfg.media.first() {
        Some(r) => r.clone(),
        None => return err_json(StatusCode::INTERNAL_SERVER_ERROR, "未配置媒体目录"),
    };
    let block: Option<(i64, String)> = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        pick_block_for(&db, t.group_id, t.size)
    };
    let dest_dir = match &block {
        Some((_, p)) => PathBuf::from(p),
        None => root.clone(),
    };
    let (target_name, _stored_path) = match move_file_into(temp.clone(), dest_dir, t.filename.clone()).await {
        Ok(v) => v,
        Err(e) => return err_json(StatusCode::INTERNAL_SERVER_ERROR, &format!("保存文件失败: {e}")),
    };
    {
        let mut tk = st.tickets.lock().unwrap_or_else(|p| p.into_inner());
        tk.remove(&b.ticket);
    }
    let st2 = st.clone();
    match tokio::task::spawn_blocking(move || do_scan(&st2)).await {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => return err_json(StatusCode::INTERNAL_SERVER_ERROR, &format!("扫描入库失败: {e}")),
        Err(e) => return err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
    auto_enqueue_variants(&st).await;
    let multi = st.cfg.media.len() > 1;
    let root_name = root
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "media".into());
    let rel = match &block {
        Some((b, _)) => format!("blk-{b}/{target_name}"),
        None => {
            if multi {
                format!("{root_name}/{target_name}")
            } else {
                target_name.clone()
            }
        }
    };
    let id = video_id(&rel);
    {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let _ = db.execute(
            "UPDATE videos SET group_id=?2 WHERE id=?1",
            params![id, t.group_id],
        );
    }
    {
        let (uname, role) = actor_name_role(&actor);
        audit_log(
            &st,
            &ci.0,
            &uname,
            role,
            "确认覆盖上传",
            &group_name_of(&st, Some(t.group_id)),
            &format!("{} · 覆盖 {} 个对象", target_name, kills.len()),
        );
    }
    Json(json!({
        "ok": true,
        "uploaded": [{"id": id, "title": video_title(&target_name), "rel": rel, "group_id": t.group_id, "block_id": block.as_ref().map(|b| b.0)}],
        "killed": kills.iter().map(|(kid, _, _)| kid.clone()).collect::<Vec<_>>(),
    }))
    .into_response()
}

#[derive(Deserialize)]
struct CancelBody {
    ticket: String,
}

async fn upload_cancel(
    State(st): State<AppState>,
    Extension(actor): Extension<Actor>,
    Extension(ci): Extension<ClientIp>,
    Json(b): Json<CancelBody>,
) -> Json<Value> {
    let owned = {
        let tk = st.tickets.lock().unwrap_or_else(|p| p.into_inner());
        tk.get(&b.ticket)
            .map(|t| t.owner == actor_key(&actor))
            .unwrap_or(false)
    };
    let mut gname = String::new();
    if owned {
        let mut tk = st.tickets.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(t) = tk.remove(&b.ticket) {
            gname = group_name_of(&st, Some(t.group_id));
            let _ = fs::remove_file(&t.temp);
        }
    }
    if !gname.is_empty() {
        let (uname, role) = actor_name_role(&actor);
        audit_log(&st, &ci.0, &uname, role, "取消覆盖上传", &gname, "");
    }
    Json(json!({ "ok": true }))
}

// ───────────────────────────── 扩容硬盘管理 handlers（仅管理员） ─────────────────────────────

async fn admin_storage_overview(State(st): State<AppState>) -> Json<Value> {
    let root_s = storage_root(&st.cfg).to_string_lossy().to_string();
    let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
    let mut blocks_by_disk: HashMap<i64, Vec<Value>> = HashMap::new();
    let mut allocated: HashMap<i64, i64> = HashMap::new();
    if let Ok(mut stmt) = db.prepare(
        "SELECT b.id, b.disk_id, b.group_id, g.name, b.size_bytes, b.path, b.note, b.created_at
         FROM storage_blocks b LEFT JOIN groups g ON g.id = b.group_id ORDER BY b.id",
    ) {
        if let Ok(iter) = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, String>(6)?,
                r.get::<_, i64>(7)?,
            ))
        }) {
            for (id, disk_id, group_id, gname, size, path, note, created) in iter.flatten() {
                let used = if path.is_empty() { 0 } else { block_used_bytes(&db, &path) };
                *allocated.entry(disk_id).or_insert(0) += size;
                blocks_by_disk.entry(disk_id).or_default().push(json!({
                    "id": id, "disk_id": disk_id, "group_id": group_id,
                    "group_name": gname.unwrap_or_default(),
                    "size_bytes": size, "used_bytes": used, "path": path,
                    "note": note, "created_at": created
                }));
            }
        }
    }
    let mut disks: Vec<Value> = Vec::new();
    if let Ok(mut stmt) = db.prepare(
        "SELECT id, kname, device, model, serial, size_bytes, usable_bytes, fs, mount_dir, status, error, created_at
         FROM storage_disks ORDER BY id",
    ) {
        if let Ok(iter) = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, i64>(5)?,
                r.get::<_, i64>(6)?,
                r.get::<_, String>(7)?,
                r.get::<_, String>(8)?,
                r.get::<_, String>(9)?,
                r.get::<_, String>(10)?,
                r.get::<_, i64>(11)?,
            ))
        }) {
            for (id, kname, device, model, serial, size, usable, fsname, mount_dir, status, error, created) in iter.flatten() {
                let alloc = *allocated.get(&id).unwrap_or(&0);
                let usable2 = if usable > 0 { usable } else { size };
                disks.push(json!({
                    "id": id, "kname": kname, "device": device, "model": model, "serial": serial,
                    "size_bytes": size, "usable_bytes": usable2,
                    "allocated_bytes": alloc, "free_bytes": (usable2 - alloc).max(0),
                    "fs": fsname, "mount_dir": mount_dir, "status": status, "error": error,
                    "mounted": is_mounted_at(&mount_dir), "created_at": created,
                    "blocks": blocks_by_disk.get(&id).cloned().unwrap_or_default(),
                }));
            }
        }
    }
    drop(db);
    Json(json!({
        "storage_root": root_s,
        "auto_disk": st.cfg.auto_disk,
        "allow_loop_disks": st.cfg.allow_loop_disks,
        "disks": disks,
    }))
}

async fn admin_storage_scan(
    State(st): State<AppState>,
    Extension(ci): Extension<ClientIp>,
) -> Json<Value> {
    let st2 = st.clone();
    match tokio::task::spawn_blocking(move || auto_provision_disks(&st2)).await {
        Ok(logs) => {
            let det = if logs.is_empty() {
                "未发现新的空硬盘".to_string()
            } else {
                logs.join("；")
            };
            audit_log(&st, &ci.0, "admin", "admin", "扫描新硬盘", "", &det);
            Json(json!({ "ok": true, "logs": logs }))
        }
        Err(e) => Json(json!({ "ok": false, "error": e.to_string(), "logs": [] })),
    }
}

async fn admin_storage_activate(
    State(st): State<AppState>,
    Extension(ci): Extension<ClientIp>,
    Path(id): Path<i64>,
) -> Json<Value> {
    let row: Option<(String, String)> = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        db.query_row(
            "SELECT device, mount_dir FROM storage_disks WHERE id=?1",
            params![id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .ok()
    };
    let (device, mount_dir) = match row {
        Some(r) => r,
        None => return Json(json!({ "ok": false, "error": "硬盘记录不存在" })),
    };
    if is_mounted_at(&mount_dir) {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let _ = db.execute(
            "UPDATE storage_disks SET status='ready', error='', updated_at=?2 WHERE id=?1",
            params![id, now_secs()],
        );
        audit_log(&st, &ci.0, "admin", "admin", "重试挂载", &device, "硬盘已处于就绪状态");
        return Json(json!({ "ok": true, "status": "ready" }));
    }
    if !block_device_present(&device) {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        let _ = db.execute(
            "UPDATE storage_disks SET status='missing', error='设备不存在（已拔出或未接入）', updated_at=?2 WHERE id=?1",
            params![id, now_secs()],
        );
        audit_log(&st, &ci.0, "admin", "admin", "重试挂载", &device, "设备不存在（已拔出或未接入）");
        return Json(json!({ "ok": false, "status": "missing", "error": "设备不存在（已拔出或未接入）" }));
    }
    let _ = fs::create_dir_all(&mount_dir);
    match cmd_out("mount", &["-o", "noatime", &device, &mount_dir]) {
        Ok(_) => {
            let usable = df_total_bytes(&mount_dir).unwrap_or(0);
            let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
            let _ = db.execute(
                "UPDATE storage_disks SET status='ready', error='',
                    usable_bytes=CASE WHEN usable_bytes>0 THEN usable_bytes ELSE ?2 END, updated_at=?3 WHERE id=?1",
                params![id, usable, now_secs()],
            );
            audit_log(&st, &ci.0, "admin", "admin", "重试挂载", &device, "重新挂载成功");
            Json(json!({ "ok": true, "status": "ready" }))
        }
        Err(e) => {
            let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
            let _ = db.execute(
                "UPDATE storage_disks SET status='error', error=?2, updated_at=?3 WHERE id=?1",
                params![id, e, now_secs()],
            );
            audit_log(&st, &ci.0, "admin", "admin", "重试挂载", &device, &format!("挂载失败：{e}"));
            Json(json!({ "ok": false, "status": "error", "error": e }))
        }
    }
}

async fn admin_storage_disk_remove(
    State(st): State<AppState>,
    Extension(ci): Extension<ClientIp>,
    Path(id): Path<i64>,
) -> Response {
    let row: Option<(String, String)> = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        db.query_row(
            "SELECT device, mount_dir FROM storage_disks WHERE id=?1",
            params![id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .ok()
    };
    let (device, mount_dir) = match row {
        Some(r) => r,
        None => return err_json(StatusCode::NOT_FOUND, "硬盘记录不存在"),
    };
    let nblocks: i64 = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        db.query_row("SELECT COUNT(*) FROM storage_blocks WHERE disk_id=?1", params![id], |r| r.get(0))
            .unwrap_or(0)
    };
    if nblocks > 0 {
        return err_json(StatusCode::CONFLICT, "该硬盘仍有存储块，请先回收后再移除");
    }
    if is_mounted_at(&mount_dir) {
        if let Err(e) = cmd_out("umount", &[&mount_dir]) {
            return err_json(StatusCode::CONFLICT, &format!("卸载失败: {e}"));
        }
    }
    let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
    let _ = db.execute("DELETE FROM storage_disks WHERE id=?1", params![id]);
    audit_log(&st, &ci.0, "admin", "admin", "移除硬盘", &device, &format!("已卸载并移除（{mount_dir}）"));
    Json(json!({ "ok": true })).into_response()
}

#[derive(Deserialize)]
struct BlockBody {
    group_id: i64,
    size_gb: f64,
    #[serde(default)]
    note: String,
}

// 从一块扩容硬盘上切出一个存储块，分配给任意分组（块大小计入该分组资源上限）
async fn admin_block_create(
    State(st): State<AppState>,
    Extension(ci): Extension<ClientIp>,
    Path(disk_id): Path<i64>,
    Json(b): Json<BlockBody>,
) -> Response {
    let size = match gb_to_bytes(b.size_gb) {
        Some(v) if v > 0 => v,
        _ => return err_json(StatusCode::BAD_REQUEST, "块大小需为大于 0 的数值（单位 GB）"),
    };
    let note: String = b.note.trim().chars().take(100).collect();
    let mut db = st.db.lock().unwrap_or_else(|p| p.into_inner());
    let disk: Option<(String, String, i64, i64, String)> = db
        .query_row(
            "SELECT kname, mount_dir, usable_bytes, size_bytes, status FROM storage_disks WHERE id=?1",
            params![disk_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .ok();
    let (kname, mount_dir, usable, dsize, status) = match disk {
        Some(d) => d,
        None => return err_json(StatusCode::NOT_FOUND, "硬盘不存在"),
    };
    if status != "ready" || !is_mounted_at(&mount_dir) {
        return err_json(StatusCode::CONFLICT, "硬盘当前未就绪（未挂载或已离线），无法分配存储块");
    }
    let (gquota, gname): (i64, String) = match db.query_row(
        "SELECT quota_bytes, name FROM groups WHERE id=?1",
        params![b.group_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    ) {
        Ok(x) => x,
        Err(_) => return err_json(StatusCode::NOT_FOUND, "分组不存在"),
    };
    if gquota <= 0 {
        return err_json(StatusCode::BAD_REQUEST, "该分组当前为不限（上限为 0），请先用「限额」设置上限后再从硬盘扩容");
    }
    let usable2 = if usable > 0 { usable } else { dsize };
    let allocated: i64 = db
        .query_row(
            "SELECT COALESCE(SUM(size_bytes),0) FROM storage_blocks WHERE disk_id=?1",
            params![disk_id],
            |r| r.get(0),
        )
        .unwrap_or(0);
    if size > usable2 - allocated {
        return err_json(
            StatusCode::BAD_REQUEST,
            &format!("超过该硬盘剩余可分配容量（剩余 {}）", fmt_bytes((usable2 - allocated).max(0))),
        );
    }
    let after = match gquota.checked_add(size) {
        Some(v) if v <= MAX_QUOTA_BYTES => v,
        _ => return err_json(StatusCode::BAD_REQUEST, "扩容后超过最大可设置上限（1,000,000 GB）"),
    };
    let tx = match db.transaction() {
        Ok(t) => t,
        Err(e) => return err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    };
    let now = now_secs();
    let note2 = if note.is_empty() {
        format!("硬盘 {kname} 分块扩容")
    } else {
        note
    };
    if let Err(e) = tx.execute(
        "INSERT INTO storage_blocks(disk_id, group_id, size_bytes, path, note, created_at) VALUES(?1,?2,?3,'',?4,?5)",
        params![disk_id, b.group_id, size, note2, now],
    ) {
        return err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
    }
    let bid = tx.last_insert_rowid();
    let bdir = PathBuf::from(&mount_dir).join(format!("blk-{bid}"));
    let bdir_s = bdir.to_string_lossy().to_string();
    if let Err(e) = fs::create_dir_all(&bdir) {
        return err_json(StatusCode::INTERNAL_SERVER_ERROR, &format!("创建存储块目录失败: {e}"));
    }
    if let Err(e) = tx.execute("UPDATE storage_blocks SET path=?2 WHERE id=?1", params![bid, bdir_s]) {
        let _ = fs::remove_dir_all(&bdir);
        return err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
    }
    if let Err(e) = tx.execute("UPDATE groups SET quota_bytes=?2 WHERE id=?1", params![b.group_id, after]) {
        return err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
    }
    if let Err(e) = tx.execute(
        "INSERT INTO storage_allocations(group_id, delta_bytes, quota_before, quota_after, operator, note, created_at)
         VALUES(?1,?2,?3,?4,?5,?6,?7)",
        params![b.group_id, size, gquota, after, "admin", note2, now],
    ) {
        return err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
    }
    if let Err(e) = tx.commit() {
        return err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
    }
    audit_log(
        &st,
        &ci.0,
        "admin",
        "admin",
        "分块扩容",
        &gname,
        &format!(
            "硬盘 {kname} 块#{bid}（{} GB）：上限 {} → {}",
            b.size_gb,
            fmt_bytes(gquota),
            fmt_bytes(after)
        ),
    );
    Json(json!({
        "ok": true, "block_id": bid, "disk_id": disk_id, "group_id": b.group_id,
        "size_bytes": size, "path": bdir_s, "quota_before": gquota, "quota_after": after,
    }))
    .into_response()
}

// 回收存储块：仅当块内无视频时允许；目录删除并从上分组上限中扣回
async fn admin_block_reclaim(
    State(st): State<AppState>,
    Extension(ci): Extension<ClientIp>,
    Path(id): Path<i64>,
) -> Response {
    let row: Option<(i64, i64, i64, String)> = {
        let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
        db.query_row(
            "SELECT disk_id, group_id, size_bytes, path FROM storage_blocks WHERE id=?1",
            params![id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .ok()
    };
    let (_disk_id, group_id, size, path) = match row {
        Some(r) => r,
        None => return err_json(StatusCode::NOT_FOUND, "存储块不存在"),
    };
    if !path.is_empty() {
        let (used, cnt): (i64, i64) = {
            let db = st.db.lock().unwrap_or_else(|p| p.into_inner());
            let used = block_used_bytes(&db, &path);
            let prefix = format!("{}/", path.trim_end_matches('/'));
            let cnt = db
                .query_row(
                    "SELECT COUNT(*) FROM videos WHERE substr(path,1,?1)=?2",
                    params![prefix.chars().count() as i64, prefix],
                    |r| r.get(0),
                )
                .unwrap_or(0);
            (used, cnt)
        };
        if cnt > 0 || used > 0 {
            return err_json(
                StatusCode::CONFLICT,
                &format!("该块内仍有 {cnt} 个视频（已用 {}），请先删除其中视频后再回收", fmt_bytes(used)),
            );
        }
        if FsPath::new(&path).exists() {
            if let Err(e) = fs::remove_dir_all(&path) {
                return err_json(StatusCode::INTERNAL_SERVER_ERROR, &format!("删除块目录失败: {e}"));
            }
        }
    }
    let mut db = st.db.lock().unwrap_or_else(|p| p.into_inner());
    let (cur, gname): (i64, String) = db
        .query_row(
            "SELECT COALESCE((SELECT quota_bytes FROM groups WHERE id=?1),0), COALESCE((SELECT name FROM groups WHERE id=?1),'')",
            params![group_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap_or((0, String::new()));
    let newq = (cur - size).max(0);
    let tx = match db.transaction() {
        Ok(t) => t,
        Err(e) => return err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    };
    let now = now_secs();
    if let Err(e) = tx.execute("DELETE FROM storage_blocks WHERE id=?1", params![id]) {
        return err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
    }
    if let Err(e) = tx.execute("UPDATE groups SET quota_bytes=?2 WHERE id=?1", params![group_id, newq]) {
        return err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
    }
    let _ = tx.execute(
        "INSERT INTO storage_allocations(group_id, delta_bytes, quota_before, quota_after, operator, note, created_at)
         VALUES(?1,?2,?3,?4,?5,?6,?7)",
        params![group_id, -size, cur, newq, "admin", format!("回收存储块 #{id}"), now],
    );
    if let Err(e) = tx.commit() {
        return err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
    }
    audit_log(
        &st,
        &ci.0,
        "admin",
        "admin",
        "回收存储块",
        &gname,
        &format!("块#{id} {}：上限 {} → {}", fmt_bytes(size), fmt_bytes(cur), fmt_bytes(newq)),
    );
    Json(json!({ "ok": true, "quota_before": cur, "quota_after": newq })).into_response()
}

async fn not_found() -> Response {
    err_json(StatusCode::NOT_FOUND, "not found")
}

async fn no_content() -> StatusCode {
    StatusCode::NO_CONTENT
}

// ──────────────── 安全加固：数据目录权限 / HTTPS 自签证书 ────────────────

/// 收紧数据目录与数据库文件权限（防本机其他用户读取会话 token / 哈希 / 审计）
fn harden_data_permissions(cfg: &Config) {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(&cfg.data, fs::Permissions::from_mode(0o700));
    for sub in ["thumbs", "branding", "tls"] {
        let p = cfg.data.join(sub);
        if p.exists() {
            let _ = fs::set_permissions(&p, fs::Permissions::from_mode(0o700));
        }
    }
    for f in ["videohub.db", "videohub.db-wal", "videohub.db-shm"] {
        let p = cfg.data.join(f);
        if p.exists() {
            let _ = fs::set_permissions(&p, fs::Permissions::from_mode(0o600));
        }
    }
    let sr = storage_root(cfg);
    if sr.exists() {
        let _ = fs::set_permissions(&sr, fs::Permissions::from_mode(0o700));
    }
}

/// 生成自签名 TLS 证书（SAN：localhost、主机名、127.0.0.1 与本机所有 IPv4）
fn generate_self_signed(cert_path: &FsPath, key_path: &FsPath) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let mut names: Vec<String> = vec!["localhost".into()];
    if let Ok(h) = fs::read_to_string("/proc/sys/kernel/hostname") {
        let h = h.trim();
        if !h.is_empty() {
            names.push(h.to_string());
        }
    }
    names.push("127.0.0.1".into());
    if let Ok(out) = std::process::Command::new("ip")
        .args(["-o", "-4", "addr", "show", "scope", "global"])
        .output()
    {
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if let Some(pos) = parts.iter().position(|x| *x == "inet") {
                if let Some(a) = parts.get(pos + 1) {
                    let ip = a.split('/').next().unwrap_or("");
                    if !ip.is_empty() && !names.iter().any(|n| n == ip) {
                        names.push(ip.to_string());
                    }
                }
            }
        }
    }
    let ck = rcgen::generate_simple_self_signed(names).map_err(|e| e.to_string())?;
    fs::write(cert_path, ck.cert.pem()).map_err(|e| e.to_string())?;
    fs::write(key_path, ck.key_pair.serialize_pem()).map_err(|e| e.to_string())?;
    let _ = fs::set_permissions(key_path, fs::Permissions::from_mode(0o600));
    Ok(())
}

// ───────────────────────────── 入口 ─────────────────────────────

#[tokio::main]
async fn main() {
    let cfg = match Config::from_args() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("参数错误: {e}\n");
            print_help();
            std::process::exit(2);
        }
    };

    if let Err(e) = fs::create_dir_all(&cfg.data) {
        eprintln!("无法创建数据目录 {}: {e}", cfg.data.display());
        std::process::exit(1);
    }
    let _ = fs::create_dir_all(cfg.data.join("thumbs"));
    if cfg.media.len() == 1 && !cfg.media[0].exists() {
        let _ = fs::create_dir_all(&cfg.media[0]);
    }
    // 启动时清理上次未完成的上传临时文件
    for m in &cfg.media {
        if let Ok(rd) = fs::read_dir(m) {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().to_string();
                if name.starts_with(".vh-upload-") && name.ends_with(".part") {
                    let _ = fs::remove_file(e.path());
                }
            }
        }
    }

    let db_path = cfg.data.join("videohub.db");
    let conn = match open_db(&db_path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("打开数据库失败 {}: {e}", db_path.display());
            std::process::exit(1);
        }
    };
    // 安全加固：数据目录 700、数据库文件 600（防本机低权用户读取）
    harden_data_permissions(&cfg);

    let ffmpeg_ok = std::process::Command::new(&cfg.ffmpeg)
        .arg("-version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);

    let hw_encoders: Vec<String> = if ffmpeg_ok { detect_transcode_encoders(&cfg.ffmpeg) } else { Vec::new() };
    println!("转码编码器可用: {}", if hw_encoders.is_empty() { "未知（ffmpeg 不可用）".to_string() } else { hw_encoders.join(", ") });

    let state: AppState = Arc::new(Inner {
        cfg: cfg.clone(),
        db: Mutex::new(conn),
        thumb_sem: tokio::sync::Semaphore::new(4),
        variant_sem: tokio::sync::Semaphore::new(1),
        scan_mu: Mutex::new(()),
        ffmpeg_ok,
        encoders: hw_encoders,
        admin_pass: cfg.admin_pass.clone(),
        tickets: Mutex::new(HashMap::new()),
        login_guard: Mutex::new(HashMap::new()),
        captchas: Mutex::new(HashMap::new()),
        match_job: Mutex::new(MatchJob::default()),
        transcode_cancel: Mutex::new(HashMap::new()),
        maint_mu: Mutex::new(()),
        rate: Mutex::new(RateBucket { tokens: 0.0, last_ms: 0 }),
    });

    // 新硬盘自动识别/初始化/挂载 + 已登记硬盘自愈（后台任务，首轮立即执行）
    {
        let st_bg = state.clone();
        tokio::spawn(async move {
            loop {
                let s = st_bg.clone();
                let logs = tokio::task::spawn_blocking(move || auto_provision_disks(&s))
                    .await
                    .unwrap_or_default();
                for l in logs {
                    println!("{l}");
                    audit_log(&st_bg, "", "system", "system", "硬盘事件", "扩容硬盘", &l);
                }
                let secs = if st_bg.cfg.auto_disk { 10 } else { 30 };
                tokio::time::sleep(Duration::from_secs(secs)).await;
            }
        });
    }

    // 维护任务调度：自动重扫 / 自动备份 / 自动清理（每 30 秒检查一次）+ 异常提醒推送检查
    {
        let st_bg = state.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(30)).await;
                let now = now_secs();
                let due: Vec<String> = {
                    let db = st_bg.db.lock().unwrap_or_else(|p| p.into_inner());
                    let mut v = Vec::new();
                    for (task, def) in [("scan", 24i64), ("backup", 24i64), ("cleanup", 24i64)] {
                        let enabled = setting_get(&db, &format!("task_{task}_enabled"))
                            .map(|x| x == "1")
                            .unwrap_or(false);
                        let interval = setting_get(&db, &format!("task_{task}_interval_hours"))
                            .and_then(|x| x.parse::<i64>().ok())
                            .unwrap_or(def)
                            .clamp(1, 168);
                        let last = setting_get(&db, &format!("task_{task}_last_at"))
                            .and_then(|x| x.parse::<i64>().ok())
                            .unwrap_or(0);
                        if enabled && now - last >= interval * 3600 {
                            v.push(task.to_string());
                        }
                    }
                    v
                };
                for task in due {
                    let s = st_bg.clone();
                    let t = task.clone();
                    let r = tokio::task::spawn_blocking(move || run_task(&s, &t, "system", "system", "")).await;
                    match r {
                        Ok(Ok(_)) => {
                            if task == "scan" {
                                auto_enqueue_variants(&st_bg).await;
                            }
                        }
                        Ok(Err(e)) => {
                            record_task(&st_bg, &task, now_secs(), &format!("失败：{e}"));
                            eprintln!("定时任务 {task} 失败: {e}");
                        }
                        Err(e) => eprintln!("定时任务 {task} 异常: {e}"),
                    }
                }
                notify_check(&st_bg).await;
            }
        });
    }

    // 启动时扫描一次
    {
        let s = state.clone();
        let r = tokio::task::spawn_blocking(move || do_scan(&s)).await;
        match r {
            Ok(Ok(v)) => println!(
                "初始扫描完成: 共 {} 个视频 (新增 {}, 更新 {}, 移除 {})",
                v["total"], v["added"], v["updated"], v["removed"]
            ),
            Ok(Err(e)) => eprintln!("初始扫描失败: {e}"),
            Err(e) => eprintln!("初始扫描任务异常: {e}"),
        }
    }
    // 扫描后 WAL 文件已生成，再收紧一次权限
    harden_data_permissions(&cfg);

    // 任一登录身份可访问（需有效会话）
    let protected_any = Router::new()
        .route("/api/logout", post(api_logout))
        .route("/api/videos", get(api_videos))
        .route("/api/videos/{id}", delete(delete_video))
        .route("/api/videos/{id}/stream", get(api_stream))
        .route("/api/videos/{id}/thumb", get(api_thumb))
        .route("/api/videos/{id}/subtitle/{idx}", get(api_subtitle))
        .route("/api/progress", put(progress_set).post(progress_set))
        .route("/api/progress/{id}", delete(progress_delete))
        .route("/api/resources", get(api_resources))
        .route("/api/upload/confirm", post(upload_confirm))
        .route("/api/upload/cancel", post(upload_cancel))
        .route(
            "/api/upload",
            post(upload_video).layer(DefaultBodyLimit::disable()),
        )
        .route("/api/messages", get(api_messages))
        .route("/api/messages/read", post(api_messages_read))
        .route("/api/messages/seen", post(api_messages_seen))
        .route("/api/messages/download-request", post(api_download_request_create))
        .route("/api/me/password", put(me_password_change))
        .route("/api/videos/{id}/download", get(admin_video_download))
        .route("/api/videos/{id}/poster", get(api_video_poster))
        .route("/api/videos/{id}/favorite", post(api_video_favorite))
        .route("/api/videos/{id}/comments", get(api_comments_list).post(api_comment_create))
        .route("/api/videos/{id}/comments/{cid}", delete(api_comment_delete))
        .route("/api/videos/{id}/danmaku", get(api_danmaku_list).post(api_danmaku_create))
        .route("/api/videos/{id}/danmaku/{did}", delete(api_danmaku_delete))
        .route_layer(middleware::from_fn_with_state(state.clone(), auth_any));

    // 仅管理员
    let protected_admin = Router::new()
        .route("/api/scan", post(api_scan))
        .route("/api/admin/groups", post(admin_group_create))
        .route(
            "/api/admin/groups/{id}",
            patch(admin_group_rename).delete(admin_group_delete),
        )
        .route("/api/admin/groups/{id}/quota", put(admin_group_quota))
        .route(
            "/api/admin/groups/{id}/storage",
            get(admin_group_allocations).post(admin_group_add_storage),
        )
        .route("/api/admin/assign", post(admin_assign))
        .route("/api/admin/videos/{id}/group", put(admin_video_group))
        .route("/api/admin/videos/{id}/copy", post(admin_video_copy))
        .route("/api/admin/videos/{id}/meta", put(admin_video_meta))
        .route(
            "/api/admin/videos/{id}/poster",
            post(admin_video_poster_upload)
                .layer(DefaultBodyLimit::disable())
                .delete(admin_video_poster_delete),
        )
        .route(
            "/api/admin/videos/{id}/variants",
            post(admin_video_variants_generate).delete(admin_video_variants_delete),
        )
        .route("/api/admin/announcements", post(admin_announcement_create))
        .route("/api/admin/announcements/{id}", delete(admin_announcement_delete))
        .route(
            "/api/admin/download-requests/{id}/review",
            post(admin_download_request_review),
        )
        .route("/api/admin/users/{id}/download", put(admin_user_download))
        .route("/api/admin/users/{id}/disabled", put(admin_user_disabled))
        .route("/api/admin/users/{id}/sessions", delete(admin_user_sessions_revoke))
        .route("/api/admin/sessions", get(admin_sessions_list))
        .route("/api/admin/sessions/{id}", delete(admin_session_revoke))
        .route("/api/admin/recycle", get(admin_recycle_list))
        .route("/api/admin/recycle/{id}/restore", post(admin_recycle_restore))
        .route("/api/admin/recycle/{id}", delete(admin_recycle_purge))
        .route("/api/admin/backups", get(admin_backup_list).post(admin_backup_create))
        .route(
            "/api/admin/backups/{name}",
            get(admin_backup_download).delete(admin_backup_delete),
        )
        .route("/api/admin/backups/{name}/restore", post(admin_backup_restore))
        .route(
            "/api/admin/settings/notify",
            get(admin_notify_get).put(admin_notify_put),
        )
        .route("/api/admin/settings/notify/test", post(admin_notify_test))
        .route("/api/admin/tasks", get(admin_tasks_get).put(admin_tasks_put))
        .route("/api/admin/tasks/run", post(admin_tasks_run))
        .route("/api/admin/users", get(admin_users).post(admin_user_create))
        .route("/api/admin/users/{id}", delete(admin_user_delete))
        .route("/api/admin/users/{id}/grants", put(admin_user_grants))
        .route("/api/admin/users/{id}/password", put(admin_user_password))
        .route("/api/admin/users/{id}/password-policy", put(admin_user_password_policy))
        .route("/api/admin/storage", get(admin_storage_overview))
        .route("/api/admin/storage/scan", post(admin_storage_scan))
        .route("/api/admin/storage/disks/{id}", delete(admin_storage_disk_remove))
        .route("/api/admin/storage/disks/{id}/activate", post(admin_storage_activate))
        .route("/api/admin/storage/disks/{id}/blocks", post(admin_block_create))
        .route("/api/admin/storage/blocks/{id}", delete(admin_block_reclaim))
        .route(
            "/api/admin/sources",
            get(admin_source_list).post(admin_source_create),
        )
        .route("/api/admin/sources/{id}", delete(admin_source_delete))
        .route("/api/admin/sources/{id}/test", post(admin_source_test))
        .route("/api/admin/audit", get(admin_audit_list))
        .route("/api/admin/audit/export", get(admin_audit_export))
        .route("/api/admin/stats", get(admin_stats))
        .route("/api/admin/stats/export", get(admin_stats_export))
        .route("/api/admin/settings", get(admin_settings_get).put(admin_settings_put))
        .route(
            "/api/admin/settings/logo",
            post(admin_logo_upload)
                .layer(DefaultBodyLimit::disable())
                .delete(admin_logo_reset),
        )
        .route("/api/admin/settings/theme", put(admin_theme_put))
        .route("/api/admin/settings/protect", put(admin_protect_put))
        .route("/api/admin/settings/transcode", put(admin_transcode_put))
        .route(
            "/api/admin/settings/meta",
            get(admin_meta_settings_get).put(admin_meta_settings_put),
        )
        .route("/api/admin/settings/meta/test", post(admin_meta_settings_test))
        .route("/api/admin/meta/poster", get(admin_meta_poster_proxy))
        .route("/api/admin/videos/match-all", post(admin_video_match_all))
        .route("/api/admin/videos/variants-all", post(admin_video_variants_all))
        .route("/api/admin/videos/match-status", get(admin_video_match_status))
        .route("/api/admin/videos/{id}/match/search", post(admin_video_match_search))
        .route("/api/admin/videos/{id}/match/apply", post(admin_video_match_apply))
        .route("/api/admin/videos/{id}/share", post(admin_video_share_create))
        .route("/api/admin/videos/{id}/subtitle", post(admin_video_subtitle_upload).layer(DefaultBodyLimit::disable()))
        .route("/api/admin/videos/{id}/subtitle/{idx}", delete(admin_video_subtitle_delete))
        .route("/api/admin/shares", get(admin_shares_list))
        .route("/api/admin/shares/{id}", delete(admin_share_revoke))
        .route("/api/admin/tokens", get(admin_tokens_list).post(admin_token_create))
        .route("/api/admin/tokens/{id}", delete(admin_token_revoke))
        .route("/api/admin/2fa", get(admin_2fa_get))
        .route("/api/admin/2fa/setup", post(admin_2fa_setup))
        .route("/api/admin/2fa/enable", post(admin_2fa_enable))
        .route("/api/admin/2fa/disable", post(admin_2fa_disable))
        .route("/api/admin/duplicates", get(admin_duplicates))
        .route("/api/admin/settings/playback", get(admin_playback_get).put(admin_playback_put))
        .route("/api/admin/settings/ldap", get(admin_ldap_get).put(admin_ldap_put))
        .route("/api/admin/settings/ldap/test", post(admin_ldap_test))
        .route("/metrics", get(admin_metrics))
        .route(
            "/api/admin/settings/theme-bg",
            post(admin_theme_bg_upload)
                .layer(DefaultBodyLimit::disable())
                .delete(admin_theme_bg_delete),
        )
        .route_layer(middleware::from_fn_with_state(state.clone(), auth_admin));

    let app = Router::new()
        .route("/", get(index))
        .route("/favicon.ico", get(no_content))
        .route("/api/health", get(api_health))
        .route("/api/site", get(api_site))
        .route("/api/site/logo", get(api_site_logo))
        .route("/api/theme/bg", get(api_theme_bg))
        .route("/api/captcha", get(api_captcha))
        .route("/api/login", post(user_login))
        .route("/api/admin/login", post(admin_login))
        .route("/s/{id}", get(share_page))
        .route("/api/share/{id}", get(api_share_info))
        .route("/api/share/{id}/auth", post(api_share_auth))
        .route("/api/share/{id}/stream", get(api_share_stream))
        .route("/api/share/{id}/download", get(api_share_download))
        .route("/manifest.webmanifest", get(pwa_manifest))
        .route("/sw.js", get(pwa_sw))
        .route("/icons/icon-192.png", get(pwa_icon_192))
        .route("/icons/icon-512.png", get(pwa_icon_512))
        .merge(protected_any)
        .merge(protected_admin)
        .fallback(not_found)
        .with_state(state.clone())
        .layer(middleware::from_fn(client_ip_mw))
        .layer(middleware::from_fn(csrf_guard))
        .layer(middleware::from_fn(security_headers));

    // 可选 HTTPS 监听（TLS 请求下会话 Cookie 自动加 Secure）
    if let Some(hp) = cfg.https_port {
        let (cert_path, key_path) = match (&cfg.tls_cert, &cfg.tls_key) {
            (Some(c), Some(k)) => (c.clone(), k.clone()),
            _ => {
                let dir = cfg.data.join("tls");
                let _ = fs::create_dir_all(&dir);
                let cp = dir.join("cert.pem");
                let kp = dir.join("key.pem");
                if !cp.exists() || !kp.exists() {
                    match generate_self_signed(&cp, &kp) {
                        Ok(()) => println!(
                            "已生成自签名 HTTPS 证书: {} / {}（SAN 含 localhost、主机名与本机 IPv4）",
                            cp.display(),
                            kp.display()
                        ),
                        Err(e) => eprintln!("生成自签名证书失败: {e}"),
                    }
                }
                (cp, kp)
            }
        };
        harden_data_permissions(&cfg);
        match axum_server::tls_rustls::RustlsConfig::from_pem_file(&cert_path, &key_path).await {
            Ok(tls_cfg) => {
                let https_app = app.clone().layer(middleware::from_fn(mark_https));
                let addr: SocketAddr = format!("0.0.0.0:{hp}").parse().unwrap();
                println!("HTTPS 监听: https://<ip>:{hp}/（证书 {}）", cert_path.display());
                tokio::spawn(async move {
                    if let Err(e) = axum_server::bind_rustls(addr, tls_cfg)
                        .serve(https_app.into_make_service_with_connect_info::<SocketAddr>())
                        .await
                    {
                        eprintln!("HTTPS 服务异常退出: {e}");
                    }
                });
            }
            Err(e) => eprintln!("加载 TLS 证书失败，HTTPS 未启用: {e}"),
        }
    }

    let listener = match tokio::net::TcpListener::bind(&cfg.listen).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("监听 {} 失败: {e}", cfg.listen);
            std::process::exit(1);
        }
    };

    println!("VideoHub {VERSION} 已启动: http://{}/", cfg.listen);
    println!("媒体目录: {:?}", cfg.media);
    println!("数据目录: {}  (数据库 {}, 缩略图 {})", cfg.data.display(), db_path.display(), cfg.data.join("thumbs").display());
    println!("ffmpeg: {} ({})", cfg.ffmpeg, if ffmpeg_ok { "可用" } else { "不可用，缩略图功能受限" });
    println!(
        "后台管理: {}（地址 http://{}/#/admin）",
        if cfg.admin_pass.is_some() { "已启用" } else { "未启用（需 --admin-pass <密码>）" },
        cfg.listen
    );
    if cfg.admin_pass.is_some() {
        println!("登录失败限速: 已启用（单账号 5 次/15 分钟锁定起步 60s，IP 20 次锁定）");
    }
    println!(
        "硬盘自动识别: {}（目录 {}，loop 设备{}）",
        if cfg.auto_disk { "开启，每 10 秒巡检" } else { "关闭" },
        storage_root(&cfg).display(),
        if cfg.allow_loop_disks { "可用（测试模式）" } else { "不处理" }
    );

    if let Err(e) = axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()).await {
        eprintln!("服务异常退出: {e}");
        std::process::exit(1);
    }
}