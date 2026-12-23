//! The windows on the screen, through the driver: which one is worked in,
//! reading it, sending one action to it, and knowing when it has settled.

use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::command::{Button, Command};
use crate::config::{Mode, WindowRef};
use crate::driver::{Client, DriverError, Reply};
use crate::folder::one_line;
use crate::instant::NOTCH;
use crate::look::{bounds, Look, Marks, Window};
use crate::picture::Pixels;

/// How long the driver may take to list a window's controls. After its own
/// second a busy computer gets a list with the end missing.
const READ_BUDGET: Duration = Duration::from_secs(5);
/// The driver's own pointer picture is a window too.
const OVERLAY: &str = "Cua.AgentCursorOverlay";
/// Width of the pictures that are only compared.
const THUMB: u32 = 200;
/// Between two of them.
const TICK: Duration = Duration::from_millis(40);
/// Equal ones in a row before a window is at rest.
const QUIET: u32 = 3;
/// Nothing visible after this long: it did nothing, or nothing to see.
const FIRST_CHANGE: Duration = Duration::from_millis(300);
/// Something is still moving: a video, a spinner. Go on anyway.
const SETTLE_CAP: Duration = Duration::from_millis(1500);
/// How long an app may take to show its window.
const LAUNCH: Duration = Duration::from_secs(10);

/// An installed app, as the system lists it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct App {
    pub name: String,
    launch_path: Option<String>,
    bundle_id: Option<String>,
}

pub(crate) struct Desk {
    pub client: Arc<Client>,
    foreground: bool,
    marks: Marks,
    /// The window worked in, and below it the ones it opened over.
    stack: Vec<Window>,
    /// Every window seen so far. A new one of the same app is a dialog.
    known: Vec<u64>,
}

fn is_gone(e: &DriverError) -> bool {
    matches!(e, DriverError::Gone)
}

impl Desk {
    pub fn new(client: Client, mode: Mode) -> Desk {
        Desk {
            client: Arc::new(client),
            foreground: mode == Mode::Drive,
            marks: Marks::default(),
            stack: Vec::new(),
            known: Vec::new(),
        }
    }

    /// Windows of other apps, the front one first.
    pub async fn windows(&self) -> Result<Vec<Window>, DriverError> {
        let reply = self.client.call("list_windows", json!({})).await?;
        let own = i64::from(std::process::id());
        let mut windows: Vec<Window> = reply.data["windows"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|w| w["is_on_screen"].as_bool() != Some(false))
            .filter_map(|w| {
                let app = one_line(w["app_name"].as_str().unwrap_or(""), 120);
                let title = one_line(w["title"].as_str().unwrap_or(""), 160);
                let pid = w["pid"].as_i64()?;
                let skip = pid == own || title.starts_with(OVERLAY) || app.is_empty();
                (!skip).then_some(Window {
                    pid,
                    id: w["window_id"].as_u64()?,
                    app,
                    title,
                    bounds: bounds(&w["bounds"]).unwrap_or_default(),
                    z: w["z_index"].as_i64().unwrap_or(0),
                })
            })
            .collect();
        windows.sort_by_key(|w| -w.z);
        Ok(windows)
    }

    pub fn window(&self) -> Option<&Window> {
        self.stack.last()
    }

    /// Chooses the window to begin in.
    pub async fn choose(&mut self, focus: Option<&WindowRef>) -> Result<(), DriverError> {
        let windows = self.windows().await?;
        self.known = windows.iter().map(|w| w.id).collect();
        let named = focus.and_then(|f| {
            let mut own = windows.iter().filter(|w| w.pid == f.pid);
            let exact = own.clone().find(|w| Some(w.id) == f.window_id);
            exact.or_else(|| own.next())
        });
        self.stack = named.or(windows.first()).cloned().into_iter().collect();
        Ok(())
    }

    /// Follows a dialog the app opened, and goes back when it closed. True
    /// when the window to work in is another one now.
    pub async fn follow(&mut self) -> Result<bool, DriverError> {
        let windows = self.windows().await?;
        let before = self.window().map(|w| w.id);
        let find = |id: u64| windows.iter().find(|w| w.id == id);
        self.stack.retain(|w| find(w.id).is_some());
        for w in &mut self.stack {
            if let Some(now) = find(w.id) {
                *w = now.clone();
            }
        }
        if let Some(top) = self.window().cloned() {
            let new = windows.iter().find(|w| {
                w.pid == top.pid
                    && w.z > top.z
                    && !self.known.contains(&w.id)
                    && w.bounds.w >= 40.0
                    && w.bounds.h >= 40.0
            });
            if let Some(new) = new {
                // A menu can be a window too, with nothing to read in it: its
                // rows are in the window it belongs to.
                if self.rows(new).await? >= 2 {
                    self.stack.push(new.clone());
                }
            }
        }
        self.known = windows.iter().map(|w| w.id).collect();
        Ok(self.window().map(|w| w.id) != before)
    }

    async fn rows(&self, w: &Window) -> Result<usize, DriverError> {
        let args = json!({"pid": w.pid, "window_id": w.id, "include_screenshot": false,
                          "tree_format": "elements"});
        match self.client.call("get_window_state", args).await {
            Ok(reply) => Ok(reply.data["elements"].as_array().map_or(0, Vec::len)),
            Err(e) if is_gone(&e) => Err(e),
            Err(_) => Ok(0),
        }
    }

    /// Reads the window, with its picture or without.
    pub async fn look(&mut self, picture: bool) -> Result<Look, DriverError> {
        let Some(window) = self.window().cloned() else {
            return Ok(Look::nothing());
        };
        let args = json!({"pid": window.pid, "window_id": window.id,
                          "include_screenshot": picture, "tree_format": "elements",
                          "timeout_ms": READ_BUDGET.as_millis() as u64});
        let Reply { data, image } = self.client.call("get_window_state", args).await?;
        let over = self.stack.len() > 1;
        Ok(Look::read(window, over, &data, image, &mut self.marks))
    }

    /// A small picture, only to compare. It does not touch what was read.
    pub async fn thumb(&self) -> Result<Option<Pixels>, DriverError> {
        let Some(w) = self.window() else {
            return Ok(None);
        };
        let args = json!({"pid": w.pid, "window_id": w.id, "display_only": true,
                          "include_accessibility_tree": false, "max_image_dimension": THUMB});
        match self.client.call("get_window_state", args).await {
            Ok(reply) => Ok(reply.image.and_then(|png| Pixels::decode(&png))),
            Err(e) if is_gone(&e) => Err(e),
            // The window closed, or it cannot be captured.
            Err(_) => Ok(None),
        }
    }

    /// After an action: waits until the window reacted. True when it changed
    /// at all since `before`.
    pub async fn settle(&self, before: Option<&Pixels>) -> Result<bool, DriverError> {
        let start = Instant::now();
        let Some(before) = before else {
            tokio::time::sleep(FIRST_CHANGE / 2).await;
            return Ok(true);
        };
        let mut last = before.clone();
        let mut changed = false;
        loop {
            tokio::time::sleep(TICK).await;
            let Some(now) = self.thumb().await? else {
                return Ok(true);
            };
            let moved = now.changed(&last);
            changed |= moved;
            let spent = start.elapsed();
            let still = changed && !moved;
            if still || (!changed && spent >= FIRST_CHANGE) || spent >= SETTLE_CAP {
                return Ok(changed);
            }
            last = now;
        }
    }

    /// Before a look to plan from: waits until nothing moves any more. One
    /// quiet moment is not enough for that. A button lets go first, and what
    /// it did shows up after.
    pub async fn rest(&self) -> Result<(), DriverError> {
        let start = Instant::now();
        let mut last = self.thumb().await?;
        let mut quiet = 0;
        while quiet < QUIET && start.elapsed() < SETTLE_CAP {
            tokio::time::sleep(TICK).await;
            let now = self.thumb().await?;
            let same = match (&now, &last) {
                (Some(a), Some(b)) => !a.changed(b),
                _ => false,
            };
            quiet = if same { quiet + 1 } else { 0 };
            last = now;
        }
        Ok(())
    }

    pub async fn cursor(&self) -> Option<(f64, f64)> {
        let reply = self.client.call("get_cursor_position", json!({})).await;
        let data = reply.ok()?.data;
        Some((data["x"].as_f64()?, data["y"].as_f64()?))
    }

    /// Size of the main display.
    pub async fn screen(&self) -> Option<(f64, f64)> {
        let reply = self.client.call("get_screen_size", json!({})).await;
        let data = reply.ok()?.data;
        Some((data["width"].as_f64()?, data["height"].as_f64()?))
    }

    /// Finds an installed app by the name the person or the model used. The
    /// driver would run a name it does not know as a command, so it only ever
    /// gets what the system's own list says.
    pub async fn app(&self, name: &str) -> Result<Result<App, String>, DriverError> {
        let reply = self.client.call("list_apps", json!({})).await?;
        let text = |v: &Value| v.as_str().map(str::to_string).filter(|s| !s.is_empty());
        let apps: Vec<App> = reply.data["apps"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|a| {
                let app = App {
                    name: text(&a["name"])?,
                    launch_path: text(&a["launch_path"]),
                    bundle_id: text(&a["bundle_id"]),
                };
                (app.launch_path.is_some() || app.bundle_id.is_some()).then_some(app)
            })
            .collect();
        Ok(pick_app(&apps, name))
    }

    /// Goes to the app's window, starting the app when it has none.
    pub async fn open_app(&mut self, app: &App) -> Result<bool, DriverError> {
        let windows = self.windows().await?;
        if let Some(w) = windows.iter().find(|w| app.owns(w)) {
            self.stack = vec![w.clone()];
            return Ok(true);
        }
        let by_id = cfg!(target_os = "macos") || app.launch_path.is_none();
        let args = match (&app.bundle_id, &app.launch_path) {
            (Some(id), _) if by_id => json!({"bundle_id": id}),
            (_, Some(path)) => json!({"launch_path": path}),
            _ => return Ok(false),
        };
        self.launch(args, windows).await
    }

    pub async fn open_url(&mut self, url: &str) -> Result<bool, DriverError> {
        let windows = self.windows().await?;
        self.launch(json!({"urls": [url]}), windows).await
    }

    /// True when a window came up for it.
    async fn launch(&mut self, args: Value, before: Vec<Window>) -> Result<bool, DriverError> {
        let start = Instant::now();
        let client = Arc::clone(&self.client);
        let reply = client.call("launch_app", args).await?;
        let pid = reply.data["pid"].as_i64();
        loop {
            let windows = self.windows().await?;
            let new = |w: &&Window| !before.iter().any(|b| b.id == w.id);
            let own = windows.iter().filter(new).find(|w| Some(w.pid) == pid);
            // A browser that was open already shows the page in its window.
            let moved = windows.iter().find(|w| {
                let old = before.iter().find(|b| b.id == w.id);
                old.is_some_and(|b| b.title != w.title)
            });
            let found = own.or(windows.iter().find(new));
            if let Some(w) = found.or(moved.filter(|_| start.elapsed() > LAUNCH / 5)) {
                self.stack = vec![w.clone()];
                self.known = windows.iter().map(|w| w.id).collect();
                return Ok(true);
            }
            if start.elapsed() > LAUNCH {
                return Ok(false);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// The driver calls for one command. `token` is the control it lands on.
    /// Points are pixels of `look`'s picture, which has to be the last one
    /// taken.
    pub fn calls(
        &self,
        command: &Command,
        token: Option<&str>,
        look: &Look,
    ) -> Vec<(&'static str, Value)> {
        let base = |more: Value| {
            let mode = if self.foreground {
                "foreground"
            } else {
                "background"
            };
            let mut args = json!({"pid": look.window.pid, "window_id": look.window.id,
                                  "delivery_mode": mode});
            if let (Some(args), Value::Object(more)) = (args.as_object_mut(), more) {
                args.extend(more);
            }
            args
        };
        match command {
            Command::Press { .. } => vec![("click", base(json!({"element_token": token})))],
            Command::Click {
                x,
                y,
                button,
                count,
            } => {
                let args = match token {
                    Some(token) => json!({"element_token": token}),
                    None => json!({"x": x, "y": y, "button": button.id(), "count": count}),
                };
                vec![("click", base(args))]
            }
            Command::Type { text, .. } => {
                let mut args = json!({"text": text, "literal": true});
                if let Some(token) = token {
                    args["element_token"] = json!(token);
                }
                vec![("type_text", base(args))]
            }
            Command::Key { keys } => {
                let keys: Vec<&str> = keys.iter().map(|k| driver_key(k)).collect();
                let (tool, mut args) = match keys.as_slice() {
                    [key] => ("press_key", json!({"key": key})),
                    keys => ("hotkey", json!({"keys": keys})),
                };
                // In front, the key goes to what has the focus.
                if let Some(token) = token.filter(|_| !self.foreground) {
                    args["element_token"] = json!(token);
                }
                vec![(tool, base(args))]
            }
            Command::Scroll { at, dx, dy } => {
                let (w, h) = look.size();
                let (x, y) = at.unwrap_or((w as i32 / 2, h as i32 / 2));
                let one = |d: i32, less: &str, more: &str| {
                    let steps = (d.abs() + NOTCH / 2) / NOTCH;
                    let args = json!({"direction": if d < 0 { less } else { more }, "by": "line",
                                      "amount": steps.clamp(1, 50), "x": x, "y": y});
                    (d != 0).then(|| ("scroll", base(args)))
                };
                let calls = [one(*dy, "up", "down"), one(*dx, "left", "right")];
                calls.into_iter().flatten().collect()
            }
            Command::Drag { x1, y1, x2, y2 } => {
                let args = json!({"from_x": x1, "from_y": y1, "to_x": x2, "to_y": y2});
                vec![("drag", base(args))]
            }
            _ => Vec::new(),
        }
    }
}

/// Does pressing the control do what a click at this point would?
pub(crate) fn whole_control(command: &Command, role: &str) -> bool {
    let plain = matches!(
        command,
        Command::Click {
            button: Button::Left,
            count: 1,
            ..
        }
    );
    let role = role.to_lowercase();
    let inside = [
        "text", "entry", "edit", "document", "canvas", "drawing", "image", "group", "pane",
        "panel", "generic", "slider", "scroll", "table", "list", "tree", "web",
    ];
    plain && !inside.iter().any(|r| role.contains(r))
}

/// `cmd` is what the grammar's `super` is on a Mac, and the other way round.
fn driver_key(key: &str) -> &str {
    match key {
        "super" if cfg!(target_os = "macos") => "cmd",
        "cmd" if !cfg!(target_os = "macos") => "super",
        "enter" => "return",
        key => key,
    }
}

impl App {
    fn owns(&self, w: &Window) -> bool {
        let app = w.app.to_lowercase();
        let program = self.launch_path.as_deref().and_then(|p| {
            let first = p.split_whitespace().next()?;
            first.rsplit(['/', '\\']).next()
        });
        app == self.name.to_lowercase() || program.is_some_and(|p| p.to_lowercase() == app)
    }
}

fn pick_app(apps: &[App], name: &str) -> Result<App, String> {
    let want = name.trim().to_lowercase();
    if want.is_empty() {
        return Err("No app was named.".into());
    }
    let exact = |a: &&App| {
        a.name.to_lowercase() == want
            || a.bundle_id
                .as_ref()
                .is_some_and(|b| b.to_lowercase() == want)
    };
    if let Some(app) = apps.iter().find(exact) {
        return Ok(app.clone());
    }
    let near: Vec<&App> = apps
        .iter()
        .filter(|a| a.name.to_lowercase().contains(&want))
        .collect();
    match near.as_slice() {
        [] => Err(format!(
            "No installed app is called {}.",
            crate::command::quote(&one_line(name, 60))
        )),
        [app, rest @ ..] if rest.iter().all(|a| a.name == app.name) => Ok((*app).clone()),
        several => {
            let names: Vec<&str> = several.iter().take(6).map(|a| a.name.as_str()).collect();
            Err(format!("Several apps match: {}.", names.join(", ")))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(name: &str, path: &str) -> App {
        App {
            name: name.into(),
            launch_path: Some(path.into()),
            bundle_id: None,
        }
    }

    #[test]
    fn only_an_installed_app_can_be_opened() {
        let apps = [
            app("Text Editor", "/usr/bin/gnome-text-editor"),
            app("Files", "nautilus --new-window"),
            app("Text Compare", "meld"),
        ];
        assert_eq!(pick_app(&apps, "files").unwrap().name, "Files");
        assert_eq!(pick_app(&apps, "editor").unwrap().name, "Text Editor");
        assert!(pick_app(&apps, "text").unwrap_err().contains("Several"));
        for command in ["rm -rf ~", "nautilus", "sh", " "] {
            assert!(pick_app(&apps, command).is_err(), "{command}");
        }
        let w = Window {
            app: "nautilus".into(),
            ..Window::default()
        };
        assert!(apps[1].owns(&w) && !apps[0].owns(&w));
    }

    #[test]
    fn a_click_on_a_button_presses_it_and_one_in_a_text_does_not() {
        let click = |count| Command::Click {
            x: 1,
            y: 1,
            button: Button::Left,
            count,
        };
        assert!(whole_control(&click(1), "push button"));
        assert!(!whole_control(&click(2), "push button"));
        assert!(!whole_control(&click(1), "AXTextArea"));
    }
}
