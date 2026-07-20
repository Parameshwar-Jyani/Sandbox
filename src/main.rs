use actix_cors::Cors;
use actix_web::{get, post, web, App, HttpResponse, HttpServer, Responder};
use libc::{rlimit, RLIMIT_AS, RLIMIT_CPU};
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use std::env;
use std::ffi::CString;
use std::fs::File;
use std::io::Read;
use std::os::fd::FromRawFd;
use std::path::PathBuf;
use std::ptr;
use std::sync::Mutex;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

// ── Shared state ──

struct AppState {
    db: Mutex<Connection>,
}

// ── Request / Response types ──

#[derive(Deserialize)]
pub struct RunPayload {
    pub script: String,
    pub mem_limit_mb: Option<u64>,
    pub cpu_limit_secs: Option<u64>,
}

#[derive(Serialize, Clone)]
struct RunRecord {
    id: i64,
    status: String,
    logs: String,
    created_at: i64,
    duration_ms: i64,
}

// ── Database helpers ──

fn database_path() -> PathBuf {
    env::var_os("SANDBOX_DB_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            env::current_dir()
                .unwrap_or_else(|_| PathBuf::from("."))
                .join("sandbox.db")
        })
}

fn open_db() -> rusqlite::Result<Connection> {
    let db_path = database_path();
    let conn = Connection::open(&db_path)?;
    conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA busy_timeout=5000;")?;
    conn.execute(
        "CREATE TABLE IF NOT EXISTS runs (
            id          INTEGER PRIMARY KEY AUTOINCREMENT,
            status      TEXT    NOT NULL,
            logs        TEXT    NOT NULL,
            created_at  INTEGER NOT NULL,
            duration_ms INTEGER NOT NULL
        )",
        [],
    )?;
    Ok(conn)
}

fn created_at_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or_default()
}

// ── Core sandbox logic (runs inside a blocking thread) ──

fn run_sandboxed(script: &str, cpu_limit_secs: Option<u64>, ram_limit_mb: Option<u64>) -> (String, String) {
    let mut logs = String::new();

    unsafe {
        // Create a pipe so the parent can capture child stdout/stderr
        let mut pipe_fds = [0i32; 2];
        if libc::pipe(pipe_fds.as_mut_ptr()) != 0 {
            return ("failed".into(), "Failed to create output pipe\n".into());
        }

        let pid = libc::fork();
        if pid < 0 {
            libc::close(pipe_fds[0]);
            libc::close(pipe_fds[1]);
            return ("failed".into(), "Fork failed\n".into());
        }

        if pid == 0 {
            // ── Child process ──
            libc::close(pipe_fds[0]);
            libc::dup2(pipe_fds[1], libc::STDOUT_FILENO);
            libc::dup2(pipe_fds[1], libc::STDERR_FILENO);
            libc::close(pipe_fds[1]);

            // Enforce CPU time limit
            if let Some(cpu) = cpu_limit_secs {
                let rlim = rlimit { rlim_cur: cpu, rlim_max: cpu };
                libc::setrlimit(RLIMIT_CPU, &rlim);
            }

            // Enforce address-space (memory) limit
            if let Some(ram) = ram_limit_mb {
                let bytes = ram * 1024 * 1024;
                let rlim = rlimit { rlim_cur: bytes, rlim_max: bytes };
                libc::setrlimit(RLIMIT_AS, &rlim);
            }

            // exec /bin/sh -c "<script>"
            let cmd  = CString::new("/bin/sh").unwrap();
            let arg0 = CString::new("sh").unwrap();
            let arg1 = CString::new("-c").unwrap();
            let arg2 = CString::new(script).unwrap();
            let args = [arg0.as_ptr(), arg1.as_ptr(), arg2.as_ptr(), ptr::null()];
            libc::execv(cmd.as_ptr(), args.as_ptr());

            // If we get here, exec failed
            eprintln!("exec failed");
            std::process::exit(127);
        }

        // ── Parent process ──
        libc::close(pipe_fds[1]);

        // Wait for the child to exit and capture the exit status
        let mut wstatus: i32 = 0;
        libc::waitpid(pid, &mut wstatus, 0);

        let mut output = String::new();
        let mut reader = File::from_raw_fd(pipe_fds[0]);
        let _ = reader.read_to_string(&mut output);
        logs.push_str(&output);

        // Determine status from exit code
        let status = if libc::WIFEXITED(wstatus) && libc::WEXITSTATUS(wstatus) == 0 {
            "completed"
        } else {
            "failed"
        };
        return (status.to_string(), logs);
    }
}

// ── Endpoints ──

#[get("/")]
async fn health() -> impl Responder {
    HttpResponse::Ok().body("Sandbox API is running")
}

#[post("/run")]
async fn run_endpoint(
    data: web::Data<AppState>,
    payload: web::Json<RunPayload>,
) -> impl Responder {
    let script = payload.script.clone();
    let cpu    = payload.cpu_limit_secs;
    let mem    = payload.mem_limit_mb;

    let started_at = Instant::now();
    let created_at = created_at_now();

    // Offload the blocking fork+exec onto a dedicated thread so other
    // sandbox requests can be processed concurrently by actix workers.
    let result = tokio::task::spawn_blocking(move || {
        run_sandboxed(&script, cpu, mem)
    })
    .await;

    let (status, logs) = match result {
        Ok(pair) => pair,
        Err(e) => ("failed".into(), format!("Internal error: {}\n", e)),
    };

    let duration_ms = started_at.elapsed().as_millis() as i64;

    // Persist to SQLite (lock is held only for the insert)
    let record = {
        let db = data.db.lock().unwrap();
        if let Err(e) = db.execute(
            "INSERT INTO runs (status, logs, created_at, duration_ms) VALUES (?1, ?2, ?3, ?4)",
            params![&status, &logs, created_at, duration_ms],
        ) {
            return HttpResponse::InternalServerError().body(format!("DB insert error: {}", e));
        }
        RunRecord {
            id: db.last_insert_rowid(),
            status,
            logs,
            created_at,
            duration_ms,
        }
    };

    HttpResponse::Ok().json(record)
}

#[get("/runs")]
async fn list_runs(data: web::Data<AppState>) -> impl Responder {
    let db = data.db.lock().unwrap();

    let mut stmt = match db.prepare(
        "SELECT id, status, logs, created_at, duration_ms FROM runs ORDER BY id DESC LIMIT 20",
    ) {
        Ok(s) => s,
        Err(e) => return HttpResponse::InternalServerError().body(format!("DB error: {}", e)),
    };

    let rows = stmt
        .query_map([], |row| {
            Ok(RunRecord {
                id:          row.get(0)?,
                status:      row.get(1)?,
                logs:        row.get(2)?,
                created_at:  row.get(3)?,
                duration_ms: row.get(4)?,
            })
        })
        .unwrap()
        .filter_map(|r| r.ok())
        .collect::<Vec<_>>();

    HttpResponse::Ok().json(rows)
}

// ── Main ──

#[actix_web::main]
async fn main() -> std::io::Result<()> {
    let conn = open_db().map_err(|e| {
        eprintln!("Failed to initialise database: {}", e);
        std::io::Error::new(std::io::ErrorKind::Other, "DB init failed")
    })?;

    let state = web::Data::new(AppState {
        db: Mutex::new(conn),
    });

    println!("🚀 Sandbox API starting on 0.0.0.0:7860");

    HttpServer::new(move || {
        App::new()
            .app_data(state.clone())
            .wrap(Cors::permissive())
            .service(health)
            .service(run_endpoint)
            .service(list_runs)
    })
    .workers(4)          // 4 actix worker threads → 4 concurrent sandboxes
    .bind(("0.0.0.0", 7860))?
    .run()
    .await
}
