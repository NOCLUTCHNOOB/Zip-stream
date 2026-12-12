// No console window behind the app on Windows.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tauri::{AppHandle, Emitter, Manager, State, UserAttentionType, WindowEvent};
use tauri_plugin_dialog::DialogExt;
use tauri_plugin_notification::NotificationExt;
use tauri_plugin_opener::OpenerExt;
use zs_app::{
    Action, CancellationToken, Done, Failure, Found, Job, Kind, Progress, QueueItem, Saved,
    SavedQueue, Unfinished,
};

#[derive(Default)]
struct Shared {
    looking: CancellationToken,
    /// One job at a time.
    running: Option<(CancellationToken, Arc<Progress>)>,
    /// The only folder the page can ask to have opened.
    result: Option<PathBuf>,
}

#[derive(Default)]
struct App(Mutex<Shared>);

impl App {
    fn lock(&self) -> MutexGuard<'_, Shared> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[tauri::command]
async fn look(app: AppHandle, state: State<'_, App>, input: String) -> Result<Found, Failure> {
    let cancel = CancellationToken::new();
    // Only the latest question matters.
    std::mem::replace(&mut state.lock().looking, cancel.clone()).cancel();
    // Linux without a configured download folder still has a home folder.
    let downloads = app
        .path()
        .download_dir()
        .or_else(|_| app.path().home_dir().map(|home| home.join("Downloads")))
        .map_err(|_| Failure::plain("Couldn't find your Downloads folder."))?;
    zs_app::look(&input, &downloads, cancel).await
}

fn saved(app: &AppHandle) -> Result<Saved, Failure> {
    app.path()
        .app_data_dir()
        .map(|dir| Saved::new(dir.join("unfinished.json")))
        .map_err(|_| Failure::plain("Couldn't find a folder for ZipStream's own data."))
}

fn queue_file(app: &AppHandle) -> Result<SavedQueue, Failure> {
    app.path()
        .app_data_dir()
        .map(|dir| SavedQueue::new(dir.join("queue.json")))
        .map_err(|_| Failure::plain("Couldn't find a folder for ZipStream's own data."))
}

/// Tells the user, also when the window is not in front, that the run waits for them.
fn call_attention(app: &AppHandle, needed: bool) {
    let Some(window) = app.get_webview_window("main") else {
        return;
    };
    let _ = window.set_title(if needed {
        "Link expired - ZipStream"
    } else {
        "ZipStream"
    });
    let _ = window.request_user_attention(needed.then_some(UserAttentionType::Critical));
}

/// A pop-up for a run that ended while the window was not in front, so the user need not
/// watch it. Nothing when they pressed Stop, or are looking at the window already.
fn notify_finished(app: &AppHandle, result: &Result<Done, Failure>) {
    let Some(window) = app.get_webview_window("main") else {
        return;
    };
    if window.is_focused().unwrap_or(true) {
        return;
    }
    let (title, body) = match result {
        Ok(done) if done.complete => ("Done", done.headline.clone()),
        Ok(done) => ("Done, with problems", done.headline.clone()),
        Err(failure) if failure.stopped => return,
        Err(failure) => ("Couldn't finish", failure.message.clone()),
    };
    // Best effort: a refused pop-up must never turn a finished run into an error.
    let _ = app.notification().builder().title(title).body(body).show();
}

#[tauri::command]
async fn start(app: AppHandle, state: State<'_, App>, job: Job) -> Result<Done, Failure> {
    let cancel = CancellationToken::new();
    let progress = Arc::new(Progress::default());
    let saved = saved(&app)?;
    {
        let mut s = state.lock();
        if s.running.is_some() {
            return Err(Failure::plain("Something is already running."));
        }
        s.looking.cancel();
        s.running = Some((cancel.clone(), progress.clone()));
        s.result = None;
    }
    let ticker = {
        let (app, progress) = (app.clone(), progress.clone());
        tauri::async_runtime::spawn(async move {
            let mut expired = false;
            loop {
                tokio::time::sleep(Duration::from_millis(150)).await;
                let now = progress.snapshot();
                if (now.state == "expired") != expired {
                    expired = !expired;
                    call_attention(&app, expired);
                }
                let _ = app.emit("progress", now);
            }
        })
    };
    // On its own task, so that a crash in it is reported instead of hanging the window.
    let run = async move { zs_app::run_tracked(job, cancel, progress, &saved).await };
    let result = tauri::async_runtime::spawn(run)
        .await
        .unwrap_or_else(|_| Err(Failure::plain("ZipStream hit an internal error.")));
    ticker.abort();
    call_attention(&app, false);
    notify_finished(&app, &result);
    let mut s = state.lock();
    s.running = None;
    s.result = result.as_ref().ok().map(|done| done.folder.clone());
    result
}

#[tauri::command]
fn stop(state: State<'_, App>) {
    if let Some((cancel, _)) = &state.lock().running {
        cancel.cancel();
    }
}

fn current(state: &State<'_, App>) -> Option<Arc<Progress>> {
    state.lock().running.as_ref().map(|(_, p)| p.clone())
}

#[tauri::command]
fn pause(state: State<'_, App>) {
    if let Some(progress) = current(&state) {
        progress.pause();
    }
}

#[tauri::command]
fn resume(state: State<'_, App>) {
    if let Some(progress) = current(&state) {
        progress.resume();
    }
}

#[tauri::command]
async fn new_link(state: State<'_, App>, link: String) -> Result<(), Failure> {
    match current(&state) {
        Some(progress) => progress.new_link(&link).await,
        None => Err(Failure::plain("Nothing is running.")),
    }
}

/// The queue as it was when the window was last open.
#[tauri::command]
fn queue_load(app: AppHandle) -> Vec<QueueItem> {
    queue_file(&app).map(|q| q.load()).unwrap_or_default()
}

/// The window sends the whole queue after every change.
#[tauri::command]
fn queue_save(app: AppHandle, items: Vec<QueueItem>) {
    if let Ok(queue) = queue_file(&app) {
        queue.save(items);
    }
}

#[tauri::command]
fn unfinished(app: AppHandle) -> Vec<Unfinished> {
    saved(&app).map(|s| s.list()).unwrap_or_default()
}

/// Takes it off the list. The files stay.
#[tauri::command]
fn forget(app: AppHandle, item: Unfinished) {
    if let Ok(saved) = saved(&app) {
        saved.remove(&item);
    }
}

#[tauri::command]
async fn choose_file(app: AppHandle) -> Option<String> {
    let picked = app.dialog().file().blocking_pick_file()?;
    Some(picked.into_path().ok()?.to_string_lossy().into_owned())
}

#[tauri::command]
async fn choose_folder(app: AppHandle) -> Option<String> {
    let picked = app.dialog().file().blocking_pick_folder()?;
    Some(picked.into_path().ok()?.to_string_lossy().into_owned())
}

#[tauri::command]
async fn choose_destination(
    app: AppHandle,
    current: String,
    kind: Kind,
    action: Action,
) -> Option<String> {
    let mut dialog = app.dialog().file();
    if let Some(parent) = Path::new(&current).parent().filter(|p| p.is_dir()) {
        dialog = dialog.set_directory(parent);
    }
    let picked = dialog.blocking_pick_folder()?.into_path().ok()?;
    Some(zs_app::place_in(&picked, &current, kind, action))
}

#[tauri::command]
fn open_result(app: AppHandle, state: State<'_, App>) -> Result<(), String> {
    let Some(folder) = state.lock().result.clone() else {
        return Ok(());
    };
    app.opener()
        .open_path(folder.to_string_lossy(), None::<&str>)
        .map_err(|e| format!("Couldn't open the folder: {e}"))
}

/// A file dragged onto the program's icon, or given on the command line.
#[tauri::command]
fn initial_input() -> Option<String> {
    let arg = std::env::args_os().nth(1)?.to_string_lossy().into_owned();
    (!arg.starts_with('-')).then_some(arg)
}

fn main() {
    zs_app::init();
    let started = tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_notification::init())
        .manage(App::default())
        .invoke_handler(tauri::generate_handler![
            look,
            start,
            stop,
            pause,
            resume,
            new_link,
            unfinished,
            forget,
            queue_load,
            queue_save,
            choose_file,
            choose_folder,
            choose_destination,
            open_result,
            initial_input
        ])
        .on_window_event(|window, event| {
            let WindowEvent::CloseRequested { api, .. } = event else {
                return;
            };
            let running = window
                .state::<App>()
                .lock()
                .running
                .as_ref()
                .map(|r| r.0.clone());
            let Some(cancel) = running else {
                return;
            };
            // Let the run stop and tidy up first, but never keep the window for long.
            api.prevent_close();
            cancel.cancel();
            let window = window.clone();
            tauri::async_runtime::spawn(async move {
                for _ in 0..60 {
                    if window.state::<App>().lock().running.is_none() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                let _ = window.destroy();
            });
        })
        .run(tauri::generate_context!());
    if let Err(e) = started {
        eprintln!("ZipStream could not start its window: {e}");
        std::process::exit(1);
    }
}
