//! Background work: a small tokio runtime in its own threads, with results delivered back on
//! the GTK main loop, so network calls never freeze the window.

use std::future::Future;
use std::sync::OnceLock;

use gtk::glib;

static RUNTIME: OnceLock<Result<tokio::runtime::Runtime, String>> = OnceLock::new();

fn runtime() -> Result<&'static tokio::runtime::Runtime, String> {
    RUNTIME
        .get_or_init(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .thread_name("dvrctl-red")
                .enable_all()
                .build()
                .map_err(|e| format!("no se pudo crear el runtime de red: {e}"))
        })
        .as_ref()
        .map_err(Clone::clone)
}

/// Runs `fut` in the background and calls `done` on the GTK thread with its output
/// (or an error if the task could not run).
pub fn run<T: Send + 'static>(
    fut: impl Future<Output = T> + Send + 'static,
    done: impl FnOnce(Result<T, String>) + 'static,
) {
    let handle = match runtime() {
        Ok(rt) => rt.spawn(fut),
        Err(e) => return done(Err(e)),
    };
    glib::spawn_future_local(async move {
        done(handle.await.map_err(|e| format!("la tarea en segundo plano falló: {e}")));
    });
}

/// Like `run`, for blocking work (keyring over D-Bus, file writes).
pub fn run_blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
    done: impl FnOnce(Result<T, String>) + 'static,
) {
    let handle = match runtime() {
        Ok(rt) => rt.spawn_blocking(work),
        Err(e) => return done(Err(e)),
    };
    glib::spawn_future_local(async move {
        done(handle.await.map_err(|e| format!("la tarea en segundo plano falló: {e}")));
    });
}
