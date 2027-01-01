//! Local agent session discovery and ATIF conversion handlers
//!
//! These endpoints scan well-known directories on the local machine for agent
//! session files (Claude Code, Qoder, QoderWork, Codex, Cursor) and convert
//! them to ATIF format for trajectory display. They work without eBPF and
//! without a populated SQLite database — pure filesystem scanning.

use actix_web::{HttpResponse, Responder, get, web};
use serde::Deserialize;

use crate::local::collector::{
    LocalSessionsResponse, convert_jsonl_to_atif, discover_local_sessions,
};

/// List all discovered local agent session files.
#[get("/api/local-sessions")]
pub async fn list_local_sessions() -> impl Responder {
    let sessions = web::block(discover_local_sessions).await;

    match sessions {
        Ok(sessions) => {
            let total = sessions.len();
            let scanned_at = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let response = LocalSessionsResponse {
                sessions,
                total,
                scanned_at,
            };
            HttpResponse::Ok().json(response)
        }
        Err(e) => {
            log::error!("Failed to discover local sessions: {}", e);
            HttpResponse::InternalServerError().body(format!("Discovery failed: {}", e))
        }
    }
}

/// Query parameters for ATIF conversion
#[derive(Deserialize)]
pub struct AtifQuery {
    /// Absolute path to the JSONL session file
    pub path: String,
}

/// Convert a local JSONL session file to an ATIF document.
///
/// Query parameter: `path` — absolute path to the `.jsonl` file
#[get("/api/local-session/atif")]
pub async fn convert_local_to_atif(query: web::Query<AtifQuery>) -> impl Responder {
    let Some(canonical) = resolve_safe_session_path(&query.path) else {
        return HttpResponse::BadRequest().body(
            "Invalid file path: must be a .jsonl/.json file under a known session directory",
        );
    };

    let path_for_log = canonical.display().to_string();
    let result = web::block(move || convert_jsonl_to_atif(&canonical)).await;

    match result {
        Ok(Ok(doc)) => HttpResponse::Ok().json(doc),
        Ok(Err(e)) => {
            log::error!("Failed to convert {} to ATIF: {}", path_for_log, e);
            HttpResponse::InternalServerError().body(format!("Conversion failed: {}", e))
        }
        Err(e) => {
            log::error!("Thread pool error converting {}: {}", path_for_log, e);
            HttpResponse::InternalServerError().body(format!("Internal error: {}", e))
        }
    }
}

/// Query parameters for file reading
#[derive(Deserialize)]
pub struct FileQuery {
    /// Absolute path to the JSONL session file
    pub path: String,
}

/// Read the raw content of a local session file.
///
/// Query parameter: `path` — absolute path to the `.jsonl` file
#[get("/api/local-session/file")]
pub async fn read_local_session_file(query: web::Query<FileQuery>) -> impl Responder {
    let Some(canonical) = resolve_safe_session_path(&query.path) else {
        return HttpResponse::BadRequest().body(
            "Invalid file path: must be a .jsonl/.json file under a known session directory",
        );
    };

    // Block on file I/O to avoid blocking the async runtime. Lossy decode:
    // a session file torn mid-write by a killed agent can end in the middle
    // of a multi-byte character, and a strict `read_to_string` would answer
    // 404 for a file that exists, hiding the complete records before the
    // tail from the raw viewer.
    let path_for_log = canonical.display().to_string();
    match web::block(move || {
        std::fs::read(&canonical).map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
    })
    .await
    {
        Ok(Ok(content)) => HttpResponse::Ok()
            .content_type("application/jsonl; charset=utf-8")
            .body(content),
        Ok(Err(e)) => {
            log::error!("Failed to read {}: {}", path_for_log, e);
            HttpResponse::NotFound().body(format!("File not found: {}", e))
        }
        Err(e) => {
            log::error!("File read task failed: {}", e);
            HttpResponse::InternalServerError().body("Internal error")
        }
    }
}

fn has_session_extension(path: &std::path::Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext == "jsonl" || ext == "json")
}

/// Resolve and validate that `path` is an absolute `.jsonl`/`.json` regular
/// file whose canonical path stays within a known session directory.
fn resolve_safe_session_path(path: &str) -> Option<std::path::PathBuf> {
    let p = std::path::Path::new(path);

    if !p.is_absolute() || !has_session_extension(p) {
        return None;
    }

    // Canonicalize to resolve symlinks and `..` traversal, then re-verify the
    // extension and regular-file type on the resolved target so symlinks cannot
    // expose arbitrary non-session files or directories inside a session root.
    let canonical = p.canonicalize().ok()?;
    if !has_session_extension(&canonical)
        || !std::fs::metadata(&canonical).is_ok_and(|meta| meta.is_file())
    {
        return None;
    }

    // Must be under $HOME/<known-session-root>
    let home = dirs::home_dir()?;
    is_under_known_session_root(&canonical, &home).then_some(canonical)
}

/// Validate that the path is a .jsonl/.json file under a known session directory.
///
/// Canonicalizes the path and ensures it starts with the user's home directory
/// joined with one of the known session root subdirs (e.g. `.claude/projects`).
#[cfg(test)]
fn is_safe_session_path(path: &str) -> bool {
    resolve_safe_session_path(path).is_some()
}

/// Session roots whose files the local viewer may open, relative to `home`.
const KNOWN_SESSION_ROOTS: [&str; 7] = [
    ".claude/projects",
    ".qoder/projects",
    ".qoderwork/projects",
    ".codex/sessions",
    ".codex/archived_sessions",
    ".cursor/projects",
    ".gemini/tmp",
];

#[cfg(test)]
#[path = "local_sessions/cline_tests.rs"]
mod cline_tests;
#[cfg(test)]
#[path = "local_sessions/gemini_tests.rs"]
mod gemini_tests;

/// Whether a canonicalized path belongs to one of the known session roots.
///
/// The candidate path is canonicalized, so a root that is itself a symlink (a
/// dotdir kept on another disk) would never match its unresolved form and every
/// session in it was answered with 400. Canonicalize the root too, falling back
/// to the literal path when it does not exist yet.
fn is_under_known_session_root(canonical: &std::path::Path, home: &std::path::Path) -> bool {
    KNOWN_SESSION_ROOTS
        .iter()
        .copied()
        .chain(
            agentsight_trajectory_collector::cline::TASKS_ROOTS
                .iter()
                .copied(),
        )
        .any(|root| {
            let base = home.join(root);
            let base = base.canonicalize().unwrap_or(base);
            canonical.starts_with(&base)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_safe_session_path_rejects_bad_ext() {
        assert!(!is_safe_session_path("/tmp/session.txt"));
        assert!(!is_safe_session_path("/tmp/session.csv"));
        assert!(!is_safe_session_path("/tmp/noext"));
        assert!(!is_safe_session_path("/tmp/session"));
        assert!(!is_safe_session_path(""));
    }

    #[test]
    fn test_is_safe_session_path_rejects_non_session_dir() {
        // /tmp is not under any known session root
        assert!(!is_safe_session_path("/tmp/session.jsonl"));
        assert!(!is_safe_session_path("/etc/passwd.json"));
    }

    #[test]
    fn session_roots_that_are_symlinks_keep_their_files_readable() {
        let tmp = std::env::temp_dir().join(format!(
            "agentsight-session-root-symlink-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        // The dotdir lives elsewhere and is linked into $HOME.
        let real_root = tmp.join("real").join("projects");
        std::fs::create_dir_all(&real_root).unwrap();
        let session = real_root.join("session.jsonl");
        std::fs::write(&session, "{}").unwrap();

        let home = tmp.join("home");
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        std::os::unix::fs::symlink(&real_root, home.join(".claude").join("projects")).unwrap();

        let canonical = session.canonicalize().unwrap();
        assert!(
            is_under_known_session_root(&canonical, &home),
            "a session under a symlinked root must stay readable"
        );

        // A file outside every root is still refused.
        let outside = tmp.join("outside.jsonl");
        std::fs::write(&outside, "{}").unwrap();
        assert!(!is_under_known_session_root(
            &outside.canonicalize().unwrap(),
            &home
        ));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_is_safe_session_path_rejects_relative() {
        assert!(!is_safe_session_path("relative/path.jsonl"));
        assert!(!is_safe_session_path("../../etc/secrets.jsonl"));
    }

    #[actix_web::test]
    async fn test_list_local_sessions_endpoint() {
        let app =
            actix_web::test::init_service(actix_web::App::new().service(list_local_sessions)).await;
        let req = actix_web::test::TestRequest::get()
            .uri("/api/local-sessions")
            .to_request();
        let resp = actix_web::test::call_service(&app, req).await;
        assert!(resp.status().is_success());
    }

    #[actix_web::test]
    async fn test_convert_local_to_atif_bad_path() {
        let app =
            actix_web::test::init_service(actix_web::App::new().service(convert_local_to_atif))
                .await;
        let req = actix_web::test::TestRequest::get()
            .uri("/api/local-session/atif?path=/tmp/notjson.txt")
            .to_request();
        let resp = actix_web::test::call_service(&app, req).await;
        assert_eq!(resp.status(), actix_web::http::StatusCode::BAD_REQUEST);
    }

    #[actix_web::test]
    async fn test_read_local_session_file_not_found() {
        let app =
            actix_web::test::init_service(actix_web::App::new().service(read_local_session_file))
                .await;
        let req = actix_web::test::TestRequest::get()
            .uri("/api/local-session/file?path=/tmp/nonexistent_file.jsonl")
            .to_request();
        let resp = actix_web::test::call_service(&app, req).await;
        // /tmp is not under a known session root → BadRequest (not NotFound)
        assert_eq!(resp.status(), actix_web::http::StatusCode::BAD_REQUEST);
    }

    #[actix_web::test]
    async fn test_read_local_session_file_bad_ext() {
        let app =
            actix_web::test::init_service(actix_web::App::new().service(read_local_session_file))
                .await;
        let req = actix_web::test::TestRequest::get()
            .uri("/api/local-session/file?path=/tmp/file.exe")
            .to_request();
        let resp = actix_web::test::call_service(&app, req).await;
        assert_eq!(resp.status(), actix_web::http::StatusCode::BAD_REQUEST);
    }

    #[actix_web::test]
    async fn rejects_symlinked_non_session_target_dirs_and_relative_paths() {
        if std::env::var_os("ANOLISA_LOCAL_SESSIONS_SAFETY_CHILD").is_none() {
            let home = tempfile::tempdir().unwrap();
            let demo = home.path().join(".claude/projects/demo");
            std::fs::create_dir_all(&demo).unwrap();
            let result = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "local_sessions::tests::rejects_symlinked_non_session_target_dirs_and_relative_paths",
                    "--nocapture",
                ])
                .current_dir(&demo)
                .env("ANOLISA_LOCAL_SESSIONS_SAFETY_CHILD", "1")
                .env("HOME", home.path())
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&result.stdout),
                String::from_utf8_lossy(&result.stderr)
            );
            return;
        }

        let home = dirs::home_dir().unwrap();
        let demo = home.join(".claude/projects/demo");
        let valid = demo.join("session.jsonl");
        std::fs::write(&valid, "{\"ok\":true}\n").unwrap();

        let secret = demo.join(".env");
        std::fs::write(&secret, "API_KEY=super-secret\n").unwrap();
        let spoof_link = demo.join("spoof.jsonl");
        std::os::unix::fs::symlink(&secret, &spoof_link).unwrap();

        let dir_json = demo.join("subdir.json");
        std::fs::create_dir_all(&dir_json).unwrap();

        // Legitimate absolute session file remains allowed.
        assert!(is_safe_session_path(valid.to_str().unwrap()));

        // Symlink to a non-.json/.jsonl target inside the same root must be rejected.
        assert!(
            !is_safe_session_path(spoof_link.to_str().unwrap()),
            "symlink to non-session file must be rejected"
        );

        // Directories with a .json/.jsonl suffix must be rejected.
        assert!(
            !is_safe_session_path(dir_json.to_str().unwrap()),
            "directory named *.json must be rejected"
        );

        // Relative paths must be rejected even when CWD is inside a known session root.
        assert!(
            !is_safe_session_path("session.jsonl"),
            "relative path inside session root CWD must be rejected"
        );
        assert!(
            !is_safe_session_path("./session.jsonl"),
            "dot-relative path inside session root CWD must be rejected"
        );

        let app =
            actix_web::test::init_service(actix_web::App::new().service(read_local_session_file))
                .await;
        for rejected in [
            spoof_link.to_str().unwrap(),
            dir_json.to_str().unwrap(),
            "session.jsonl",
        ] {
            let query = url::form_urlencoded::Serializer::new(String::new())
                .append_pair("path", rejected)
                .finish();
            let req = actix_web::test::TestRequest::get()
                .uri(&format!("/api/local-session/file?{query}"))
                .to_request();
            let resp = actix_web::test::call_service(&app, req).await;
            assert_eq!(
                resp.status(),
                actix_web::http::StatusCode::BAD_REQUEST,
                "expected 400 for {rejected}"
            );
        }
    }
}
