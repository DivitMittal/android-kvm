use std::future::Future;
use std::process::{Child, Command};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use futures_util::StreamExt;
use input_capture::{CaptureEvent, InputCapture, Position};
use input_event::{
  BTN_BACK, BTN_FORWARD, BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, Event, KeyboardEvent, PointerEvent,
};
use tracing::{debug, info, warn};

use crate::config::Config;
use crate::edge::Edge;
use crate::scrcpy::shell_words;
use crate::scrcpy_control::{
  MouseButton, ScrcpyServerControl, ScrcpyServerOptions, adb_command, ensure_success,
};

const ANDROID_CAPTURE_HANDLE: u64 = 1;
const STAY_AWAKE_SETTING: &str = "stay_on_while_plugged_in";
const STAY_AWAKE_WHILE_USB_CONNECTED: &str = "2";

pub struct Runtime {
  config: Config,
}

impl Runtime {
  pub fn new(config: Config) -> Self {
    Self { config }
  }

  pub fn command_preview(config: &Config) -> String {
    let mut commands = vec![ScrcpyServerControl::command_preview(ScrcpyServerOptions {
      adb: &config.adb_binary,
      serial: config.scrcpy.serial.as_deref(),
      scrcpy_binary: &config.scrcpy.binary,
      server_path: config.scrcpy_server_path.as_deref(),
      port: config.control_port,
      power_on: config.power_on_on_connect,
    })];

    if let Some((binary, args)) = audio_command_parts(config) {
      let words = std::iter::once(binary.as_str()).chain(args.iter().map(String::as_str));
      commands.push(shell_words(words));
    }

    commands.join("\n")
  }

  pub fn run(&self) -> Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
      .enable_all()
      .build()
      .context("failed to create runtime")?;
    let local = tokio::task::LocalSet::new();

    local.block_on(&runtime, self.run_async())
  }

  async fn run_async(&self) -> Result<()> {
    let mut capture = InputCapture::new(None, Arc::new(Mutex::new(None)))
      .await
      .context("failed to create lan-mouse input capture backend")?;
    capture
      .create(
        ANDROID_CAPTURE_HANDLE,
        to_capture_position(self.config.android_edge),
      )
      .await
      .context("failed to create Android edge capture")?;

    info!(edge = ?self.config.android_edge, "watching Android edge");

    self
      .run_capture_loop(&mut capture, || {
        std::future::ready(self.start_android_focus())
      })
      .await
  }

  async fn run_capture_loop<C, S, Start, StartFuture, CaptureError>(
    &self,
    capture: &mut C,
    mut start_android_focus: Start,
  ) -> Result<()>
  where
    C: CaptureRuntime<CaptureError> + Unpin,
    S: FocusSession,
    Start: FnMut() -> StartFuture,
    StartFuture: Future<Output = Result<S>>,
    CaptureError: std::error::Error + Send + Sync + 'static,
  {
    let _runtime_audio = if self.config.audio_always_on {
      self.start_audio()?.map(AudioSession::new)
    } else {
      None
    };
    let mut active = None;
    let mut pending_activation = None;
    let mut idle_notice_logged = false;
    let mut idle = tokio::time::interval(Duration::from_secs(5));

    loop {
      tokio::select! {
        event = capture.next() => {
          let Some(event) = event else {
            break;
          };
          let (handle, event) = event.context("input capture failed")?;
          if handle != ANDROID_CAPTURE_HANDLE {
            continue;
          }

          match event {
            CaptureEvent::Begin if active.is_none() && pending_activation.is_none() => {
              idle_notice_logged = false;
              pending_activation = Some(SwipeActivation::new(
                self.config.android_edge,
                self.config.activation_pixels,
              ));
              info!(
                edge = ?self.config.android_edge,
                activation_pixels = self.config.activation_pixels,
                "Android edge armed; keep swiping through the edge to activate",
              );
            }
            CaptureEvent::Input(Event::Pointer(pointer_event)) => {
              if let Some(session) = active.as_mut() {
                if self.handle_pointer_event(session, pointer_event)? {
                  self.release_to_host(&mut active, capture).await?;
                }
              } else if let Some(activation) = pending_activation.as_mut() {
                match activation.update(pointer_event) {
                  SwipeActivationDecision::Activate => {
                    pending_activation = None;
                    active = Some(start_android_focus().await?);
                    self.log_focus_change(FocusTarget::Android);
                    // Home Android's cursor to the host-adjacent edge before
                    // forwarding motion, so relative deltas start from a known
                    // position instead of wherever the new UHID device landed.
                    if let Some(session) = active.as_mut() {
                      let (home_dx, home_dy) = session.pointer_mut().home();
                      session.move_mouse(home_dx, home_dy)?;
                    }
                    if let Some(session) = active.as_mut()
                      && self.handle_pointer_event(session, pointer_event)?
                    {
                      self.release_to_host(&mut active, capture).await?;
                    }
                  }
                  SwipeActivationDecision::Release => {
                    pending_activation = None;
                    capture.release_capture().await?;
                    self.log_focus_change(FocusTarget::Host);
                  }
                  SwipeActivationDecision::Wait => {}
                }
              }
            }
            CaptureEvent::Input(Event::Keyboard(keyboard_event)) => {
              if let Some(session) = active.as_mut() {
                self.handle_keyboard_event(session, keyboard_event)?;
              }
            }
            CaptureEvent::Begin => {}
          }
        }
        _ = idle.tick(), if active.is_none()
          && pending_activation.is_none()
          && !idle_notice_logged =>
        {
          idle_notice_logged = true;
          info!(
            edge = ?self.config.android_edge,
            help = host_capture_help(),
            "waiting for edge capture",
          );
        }
      }
    }

    Ok(())
  }

  fn start_android_focus(&self) -> Result<ActiveSession> {
    let stay_awake = if self.config.keep_awake_while_connected {
      Some(StayAwakeGuard::enable(Box::new(AdbDeviceSettings::new(
        &self.config.adb_binary,
        self.config.scrcpy.serial.as_deref(),
      )))?)
    } else {
      None
    };
    let control = ScrcpyServerControl::start(ScrcpyServerOptions {
      adb: &self.config.adb_binary,
      serial: self.config.scrcpy.serial.as_deref(),
      scrcpy_binary: &self.config.scrcpy.binary,
      server_path: self.config.scrcpy_server_path.as_deref(),
      port: self.config.control_port,
      power_on: self.config.power_on_on_connect,
    })?;
    let audio = if self.config.audio_always_on {
      None
    } else {
      self.start_audio()?.map(AudioSession::new)
    };

    Ok(ActiveSession {
      audio,
      control,
      pointer: VirtualAndroidPointer::new(
        self.config.android_edge,
        self.android_bounds()?,
        self.config.release_pixels,
      ),
      stay_awake,
    })
  }

  async fn release_to_host<C, S, CaptureError>(
    &self,
    active: &mut Option<S>,
    capture: &mut C,
  ) -> Result<()>
  where
    C: CaptureRuntime<CaptureError>,
    S: FocusSession,
    CaptureError: std::error::Error + Send + Sync + 'static,
  {
    let stop_result = self.stop_android_focus(active);
    capture.release_capture().await?;
    stop_result?;
    self.log_focus_change(FocusTarget::Host);
    Ok(())
  }

  fn start_audio(&self) -> Result<Option<Child>> {
    let Some((binary, args)) = audio_command_parts(&self.config) else {
      return Ok(None);
    };

    let mut command = Command::new(&binary);
    command.args(args);
    debug!(binary, "starting scrcpy audio process");

    command
      .spawn()
      .map(Some)
      .with_context(|| format!("failed to start audio with {binary}"))
  }

  fn stop_android_focus<S: FocusSession>(&self, active: &mut Option<S>) -> Result<()> {
    let Some(mut session) = active.take() else {
      return Ok(());
    };

    session.stop()
  }

  fn log_focus_change(&self, focus: FocusTarget) {
    info!(focus = focus.as_str(), "focus changed");
  }

  fn handle_pointer_event<S: FocusSession>(
    &self,
    session: &mut S,
    pointer_event: PointerEvent,
  ) -> Result<bool> {
    match pointer_event {
      PointerEvent::Motion { dx, dy, .. } => {
        let dx = (dx as f32 * self.config.pointer_scale).round() as i32;
        let dy = (dy as f32 * self.config.pointer_scale).round() as i32;
        if session.pointer_mut().update(dx, dy) {
          return Ok(true);
        }
        session.move_mouse(dx, dy)?;
      }
      PointerEvent::Button { button, state, .. } => {
        if let Some(button) = to_mouse_button(button) {
          session.set_mouse_button(button, state != 0)?;
        }
      }
      PointerEvent::Axis { axis, value, .. } => {
        let amount = value.round() as i32;
        match axis {
          0 => session.scroll_mouse(0, amount)?,
          1 => session.scroll_mouse(amount, 0)?,
          _ => {}
        }
      }
      PointerEvent::AxisDiscrete120 { axis, value } => {
        let amount = value / 120;
        match axis {
          0 => session.scroll_mouse(0, amount)?,
          1 => session.scroll_mouse(amount, 0)?,
          _ => {}
        }
      }
    }

    Ok(false)
  }

  fn handle_keyboard_event<S: FocusSession>(
    &self,
    session: &mut S,
    keyboard_event: KeyboardEvent,
  ) -> Result<()> {
    if let KeyboardEvent::Key { key, state, .. } = keyboard_event {
      session.set_key(key, state != 0)?;
    }

    Ok(())
  }

  fn android_bounds(&self) -> Result<VirtualAndroidBounds> {
    let bounds = if let (Some(width), Some(height)) =
      (self.config.android_width, self.config.android_height)
    {
      VirtualAndroidBounds { width, height }
    } else {
      match discover_android_bounds(
        &self.config.adb_binary,
        self.config.scrcpy.serial.as_deref(),
      ) {
        Ok(bounds) => bounds,
        Err(error) => {
          warn!(
            error = %error,
            width = DEFAULT_ANDROID_WIDTH,
            height = DEFAULT_ANDROID_HEIGHT,
            "failed to discover Android display size; using fallback virtual bounds",
          );
          VirtualAndroidBounds {
            width: DEFAULT_ANDROID_WIDTH,
            height: DEFAULT_ANDROID_HEIGHT,
          }
        }
      }
    };

    let release_pixels = i32::try_from(self.config.release_pixels)
      .context("release-pixels is too large for Android geometry")?;
    if release_pixels >= bounds.width || release_pixels >= bounds.height {
      bail!("release-pixels must be smaller than the Android display dimensions");
    }

    Ok(bounds)
  }
}

trait CaptureRuntime<E>:
  futures_util::Stream<Item = std::result::Result<(u64, CaptureEvent), E>>
{
  fn release_capture(&mut self) -> impl Future<Output = Result<()>> + '_;
}

impl CaptureRuntime<input_capture::CaptureError> for InputCapture {
  async fn release_capture(&mut self) -> Result<()> {
    self.release().await.context("failed to release capture")
  }
}

trait FocusSession {
  fn pointer_mut(&mut self) -> &mut VirtualAndroidPointer;

  fn move_mouse(&mut self, dx: i32, dy: i32) -> Result<()>;

  fn set_mouse_button(&mut self, button: MouseButton, pressed: bool) -> Result<()>;

  fn scroll_mouse(&mut self, hscroll: i32, vscroll: i32) -> Result<()>;

  fn set_key(&mut self, linux_key: u32, pressed: bool) -> Result<()>;

  fn stop(&mut self) -> Result<()>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum FocusTarget {
  Android,
  Host,
}

impl FocusTarget {
  fn as_str(self) -> &'static str {
    match self {
      Self::Android => "android",
      Self::Host => "host",
    }
  }
}

struct ActiveSession {
  audio: Option<AudioSession>,
  control: ScrcpyServerControl,
  pointer: VirtualAndroidPointer,
  stay_awake: Option<StayAwakeGuard>,
}

impl ActiveSession {
  fn stop(&mut self) -> Result<()> {
    self.audio.take();
    self.control.stop()?;
    if let Some(stay_awake) = self.stay_awake.as_mut() {
      stay_awake.restore()?;
    }
    Ok(())
  }
}

trait DeviceSettings {
  fn get_global_setting(&self, name: &str) -> Result<Option<String>>;

  fn put_global_setting(&self, name: &str, value: &str) -> Result<()>;

  fn delete_global_setting(&self, name: &str) -> Result<()>;
}

struct AdbDeviceSettings {
  adb: String,
  serial: Option<String>,
}

impl AdbDeviceSettings {
  fn new(adb: &str, serial: Option<&str>) -> Self {
    Self {
      adb: adb.to_string(),
      serial: serial.map(str::to_string),
    }
  }
}

impl DeviceSettings for AdbDeviceSettings {
  fn get_global_setting(&self, name: &str) -> Result<Option<String>> {
    let output = adb_command(&self.adb, self.serial.as_deref())
      .args(["shell", "settings", "get", "global", name])
      .output()
      .with_context(|| format!("failed to read Android global setting {name}"))?;
    ensure_success(output.status, "adb shell settings get global")?;

    let value = String::from_utf8(output.stdout)
      .context("Android settings output was not UTF-8")?
      .trim()
      .to_string();
    if value == "null" {
      Ok(None)
    } else {
      Ok(Some(value))
    }
  }

  fn put_global_setting(&self, name: &str, value: &str) -> Result<()> {
    ensure_success(
      adb_command(&self.adb, self.serial.as_deref())
        .args(["shell", "settings", "put", "global", name, value])
        .status()
        .with_context(|| format!("failed to write Android global setting {name}"))?,
      "adb shell settings put global",
    )
  }

  fn delete_global_setting(&self, name: &str) -> Result<()> {
    ensure_success(
      adb_command(&self.adb, self.serial.as_deref())
        .args(["shell", "settings", "delete", "global", name])
        .status()
        .with_context(|| format!("failed to delete Android global setting {name}"))?,
      "adb shell settings delete global",
    )
  }
}

struct StayAwakeGuard {
  settings: Box<dyn DeviceSettings>,
  previous_value: Option<String>,
  restored: bool,
}

impl StayAwakeGuard {
  fn enable(settings: Box<dyn DeviceSettings>) -> Result<Self> {
    let previous_value = settings.get_global_setting(STAY_AWAKE_SETTING)?;
    settings.put_global_setting(STAY_AWAKE_SETTING, STAY_AWAKE_WHILE_USB_CONNECTED)?;

    Ok(Self {
      settings,
      previous_value,
      restored: false,
    })
  }

  fn restore(&mut self) -> Result<()> {
    if self.restored {
      return Ok(());
    }

    if let Some(previous_value) = &self.previous_value {
      self
        .settings
        .put_global_setting(STAY_AWAKE_SETTING, previous_value)?;
    } else {
      self.settings.delete_global_setting(STAY_AWAKE_SETTING)?;
    }
    self.restored = true;
    Ok(())
  }
}

impl Drop for StayAwakeGuard {
  fn drop(&mut self) {
    if let Err(e) = self.restore() {
      debug!(error = %e, "failed to restore Android stay-awake setting");
    }
  }
}

impl FocusSession for ActiveSession {
  fn pointer_mut(&mut self) -> &mut VirtualAndroidPointer {
    &mut self.pointer
  }

  fn move_mouse(&mut self, dx: i32, dy: i32) -> Result<()> {
    self.control.move_mouse(dx, dy)
  }

  fn set_mouse_button(&mut self, button: MouseButton, pressed: bool) -> Result<()> {
    self.control.set_mouse_button(button, pressed)
  }

  fn scroll_mouse(&mut self, hscroll: i32, vscroll: i32) -> Result<()> {
    self.control.scroll_mouse(hscroll, vscroll)
  }

  fn set_key(&mut self, linux_key: u32, pressed: bool) -> Result<()> {
    self.control.set_key(linux_key, pressed)
  }

  fn stop(&mut self) -> Result<()> {
    ActiveSession::stop(self)
  }
}

impl Drop for ActiveSession {
  fn drop(&mut self) {
    let _ = self.stop();
  }
}

struct AudioSession {
  child: Child,
}

impl AudioSession {
  fn new(child: Child) -> Self {
    Self { child }
  }
}

impl Drop for AudioSession {
  fn drop(&mut self) {
    if let Err(e) = self.child.kill() {
      debug!(error = %e, "failed to kill audio scrcpy process");
    }
    if let Err(e) = self.child.wait() {
      debug!(error = %e, "failed to wait for audio scrcpy process");
    }
  }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SwipeActivationDecision {
  Wait,
  Activate,
  Release,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct SwipeActivation {
  edge: Edge,
  threshold: i32,
  outward_pixels: i32,
  inward_pixels: i32,
}

impl SwipeActivation {
  fn new(edge: Edge, activation_pixels: u32) -> Self {
    Self {
      edge,
      threshold: (activation_pixels as i32).max(1),
      outward_pixels: 0,
      inward_pixels: 0,
    }
  }

  fn update(&mut self, pointer_event: PointerEvent) -> SwipeActivationDecision {
    let PointerEvent::Motion { dx, dy, .. } = pointer_event else {
      return SwipeActivationDecision::Wait;
    };

    let motion = outward_motion(self.edge, dx, dy);
    if motion > 0 {
      self.outward_pixels += motion;
      self.inward_pixels = 0;
    } else if motion < 0 {
      self.inward_pixels += -motion;
      self.outward_pixels = 0;
    }

    if self.outward_pixels >= self.threshold {
      SwipeActivationDecision::Activate
    } else if self.inward_pixels >= self.threshold {
      SwipeActivationDecision::Release
    } else {
      SwipeActivationDecision::Wait
    }
  }
}

fn outward_motion(edge: Edge, dx: f64, dy: f64) -> i32 {
  let motion = match edge {
    Edge::Left => -dx,
    Edge::Right => dx,
    Edge::Top => -dy,
    Edge::Bottom => dy,
  };

  motion.round() as i32
}

fn audio_command_parts(config: &Config) -> Option<(String, Vec<String>)> {
  if !config.scrcpy.audio_enabled {
    return None;
  }

  let mut args = Vec::new();
  if let Some(serial) = &config.scrcpy.serial {
    args.push("--serial".to_string());
    args.push(serial.clone());
  }
  args.extend([
    "--no-video".to_string(),
    "--no-window".to_string(),
    "--no-control".to_string(),
    format!("--audio-buffer={}", config.scrcpy.audio_buffer_ms),
  ]);
  args.extend(config.scrcpy.extra_args.clone());

  Some((config.scrcpy.binary.clone(), args))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct VirtualAndroidBounds {
  width: i32,
  height: i32,
}

const DEFAULT_ANDROID_WIDTH: i32 = 1080;
const DEFAULT_ANDROID_HEIGHT: i32 = 2400;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct VirtualAndroidPointer {
  edge: Edge,
  bounds: VirtualAndroidBounds,
  release_pixels: i32,
  x: i32,
  y: i32,
  release_armed: bool,
}

impl VirtualAndroidPointer {
  fn new(edge: Edge, bounds: VirtualAndroidBounds, release_pixels: u32) -> Self {
    let release_pixels = release_pixels as i32;
    let (x, y) = entry_position(edge, bounds, release_pixels);

    Self {
      edge,
      bounds,
      release_pixels,
      x,
      y,
      release_armed: false,
    }
  }

  fn update(&mut self, dx: i32, dy: i32) -> bool {
    self.x = (self.x + dx).clamp(0, self.bounds.width - 1);
    self.y = (self.y + dy).clamp(0, self.bounds.height - 1);

    if self.is_interior() {
      self.release_armed = true;
    }

    self.release_armed && self.is_at_host_edge()
  }

  fn is_interior(&self) -> bool {
    match self.edge {
      Edge::Left => self.x < self.bounds.width - self.release_pixels,
      Edge::Right => self.x >= self.release_pixels,
      Edge::Top => self.y < self.bounds.height - self.release_pixels,
      Edge::Bottom => self.y >= self.release_pixels,
    }
  }

  fn is_at_host_edge(&self) -> bool {
    match self.edge {
      Edge::Left => self.x >= self.bounds.width - self.release_pixels,
      Edge::Right => self.x < self.release_pixels,
      Edge::Top => self.y >= self.bounds.height - self.release_pixels,
      Edge::Bottom => self.y < self.release_pixels,
    }
  }

  /// Park the entry axis on the host-adjacent edge and return the relative
  /// delta that homes Android's real (relative UHID) cursor there.
  ///
  /// A freshly created UHID mouse device starts at an Android-chosen position
  /// we can't observe, so forwarding relative motion from there overshoots.
  /// Android clamps the pointer to the display, so an oversized delta lands it
  /// exactly on the edge regardless of its start — a known origin motion can
  /// continue from. The cross axis is left untouched (it does not affect
  /// release-edge detection).
  fn home(&mut self) -> (i32, i32) {
    match self.edge {
      Edge::Right => {
        self.x = 0;
        (-(self.bounds.width), 0)
      }
      Edge::Left => {
        self.x = self.bounds.width - 1;
        (self.bounds.width, 0)
      }
      Edge::Bottom => {
        self.y = 0;
        (0, -(self.bounds.height))
      }
      Edge::Top => {
        self.y = self.bounds.height - 1;
        (0, self.bounds.height)
      }
    }
  }
}

fn discover_android_bounds(adb: &str, serial: Option<&str>) -> Result<VirtualAndroidBounds> {
  let mut command = Command::new(adb);
  if let Some(serial) = serial {
    command.args(["-s", serial]);
  }
  let output = command
    .args(["shell", "wm", "size"])
    .output()
    .with_context(|| format!("failed to execute {adb} shell wm size"))?;
  if !output.status.success() {
    bail!("adb shell wm size exited with {}", output.status);
  }
  let stdout =
    String::from_utf8(output.stdout).context("adb shell wm size output was not UTF-8")?;
  parse_wm_size(&stdout).context("failed to parse adb shell wm size output")
}

fn parse_wm_size(output: &str) -> Option<VirtualAndroidBounds> {
  output.lines().find_map(|line| {
    let size = line.strip_prefix("Physical size: ")?;
    let (width, height) = size.split_once('x')?;
    let bounds = VirtualAndroidBounds {
      width: width.parse().ok()?,
      height: height.parse().ok()?,
    };
    (bounds.width > 0 && bounds.height > 0).then_some(bounds)
  })
}

fn entry_position(edge: Edge, bounds: VirtualAndroidBounds, release_pixels: i32) -> (i32, i32) {
  match edge {
    Edge::Left => (bounds.width - release_pixels, bounds.height / 2),
    Edge::Right => (release_pixels - 1, bounds.height / 2),
    Edge::Top => (bounds.width / 2, bounds.height - release_pixels),
    Edge::Bottom => (bounds.width / 2, release_pixels - 1),
  }
}

fn host_capture_help() -> &'static str {
  #[cfg(target_os = "macos")]
  {
    "check Accessibility/Input Monitoring permissions and lan-mouse edge conflicts"
  }

  #[cfg(windows)]
  {
    "check Windows input-hook permissions and lan-mouse edge conflicts"
  }

  #[cfg(all(unix, not(target_os = "macos")))]
  {
    "check Wayland/X11 input-capture availability, desktop portal permissions, and lan-mouse edge conflicts"
  }
}

#[cfg(not(any(unix, windows)))]
fn host_capture_help() -> &'static str {
  "check whether lan-mouse has an input-capture backend for this host OS"
}

fn to_capture_position(edge: Edge) -> Position {
  match edge {
    Edge::Left => Position::Left,
    Edge::Right => Position::Right,
    Edge::Top => Position::Top,
    Edge::Bottom => Position::Bottom,
  }
}

fn to_mouse_button(button: u32) -> Option<MouseButton> {
  match button {
    BTN_LEFT => Some(MouseButton::Left),
    BTN_RIGHT => Some(MouseButton::Right),
    BTN_MIDDLE => Some(MouseButton::Middle),
    BTN_BACK => Some(MouseButton::Back),
    BTN_FORWARD => Some(MouseButton::Forward),
    _ => None,
  }
}

#[cfg(test)]
mod tests {
  use std::cell::{Cell, RefCell};
  use std::collections::VecDeque;
  use std::io;
  use std::pin::Pin;
  use std::rc::Rc;
  use std::task::{Context as TaskContext, Poll};

  use super::*;

  #[test]
  fn maps_edges_to_capture_positions() {
    assert_eq!(to_capture_position(Edge::Left), Position::Left);
    assert_eq!(to_capture_position(Edge::Right), Position::Right);
    assert_eq!(to_capture_position(Edge::Top), Position::Top);
    assert_eq!(to_capture_position(Edge::Bottom), Position::Bottom);
  }

  #[test]
  fn maps_pointer_buttons_to_hid_buttons() {
    assert_eq!(to_mouse_button(BTN_LEFT), Some(MouseButton::Left));
    assert_eq!(to_mouse_button(BTN_RIGHT), Some(MouseButton::Right));
    assert_eq!(to_mouse_button(BTN_MIDDLE), Some(MouseButton::Middle));
  }

  #[test]
  fn builds_audio_only_scrcpy_command_when_audio_is_enabled() {
    let mut config = Config::default();
    config.scrcpy.binary = "scrcpy-test".to_string();
    config.scrcpy.serial = Some("device-1".to_string());
    config.scrcpy.audio_buffer_ms = 250;

    let (binary, args) = audio_command_parts(&config).unwrap();

    assert_eq!(binary, "scrcpy-test");
    assert_eq!(
      args,
      vec![
        "--serial".to_string(),
        "device-1".to_string(),
        "--no-video".to_string(),
        "--no-window".to_string(),
        "--no-control".to_string(),
        "--audio-buffer=250".to_string(),
      ]
    );
  }

  #[test]
  fn dry_run_preview_matches_direct_control_runtime_commands() {
    let config = Config {
      adb_binary: "adb-test".to_string(),
      scrcpy: crate::scrcpy::ScrcpyConfig {
        binary: "scrcpy-test".to_string(),
        serial: Some("device-1".to_string()),
        audio_buffer_ms: 250,
        ..crate::scrcpy::ScrcpyConfig::default()
      },
      ..Config::default()
    };

    let preview = Runtime::command_preview(&config);

    assert!(preview.contains("adb-test -s device-1 push '<scrcpy-server-from-scrcpy>'"));
    assert!(preview.contains("adb-test -s device-1 reverse 'localabstract:scrcpy_<random-scid>'"));
    assert!(preview.contains("adb-test -s device-1 shell CLASSPATH=/data/local/tmp/scrcpy-server.jar app_process / com.genymobile.scrcpy.Server"));
    assert!(preview.contains("video=false audio=false control=true"));
    assert!(preview.contains("power_on=false"));
    assert!(preview.contains(
      "scrcpy-test --serial device-1 --no-video --no-window --no-control --audio-buffer=250"
    ));
    assert!(!preview.contains("--keyboard=uhid"));
    assert!(!preview.contains("--mouse=uhid"));
  }

  #[test]
  fn dry_run_preview_enables_power_on_when_configured() {
    let config = Config {
      power_on_on_connect: true,
      ..Config::default()
    };

    let preview = Runtime::command_preview(&config);

    assert!(preview.contains("power_on=true"));
  }

  #[test]
  fn stay_awake_guard_restores_previous_android_setting() {
    let settings = FakeDeviceSettings::new("3");
    let calls = Rc::clone(&settings.calls);

    let mut guard = StayAwakeGuard::enable(Box::new(settings)).unwrap();
    guard.restore().unwrap();

    assert_eq!(
      calls.borrow().as_slice(),
      [
        SettingsCall::Get(STAY_AWAKE_SETTING.to_string()),
        SettingsCall::Put(
          STAY_AWAKE_SETTING.to_string(),
          STAY_AWAKE_WHILE_USB_CONNECTED.to_string(),
        ),
        SettingsCall::Put(STAY_AWAKE_SETTING.to_string(), "3".to_string()),
      ]
    );
  }

  #[test]
  fn stay_awake_guard_restores_only_once() {
    let settings = FakeDeviceSettings::new("0");
    let calls = Rc::clone(&settings.calls);

    let mut guard = StayAwakeGuard::enable(Box::new(settings)).unwrap();
    guard.restore().unwrap();
    guard.restore().unwrap();

    assert_eq!(
      calls.borrow().as_slice(),
      [
        SettingsCall::Get(STAY_AWAKE_SETTING.to_string()),
        SettingsCall::Put(
          STAY_AWAKE_SETTING.to_string(),
          STAY_AWAKE_WHILE_USB_CONNECTED.to_string(),
        ),
        SettingsCall::Put(STAY_AWAKE_SETTING.to_string(), "0".to_string()),
      ]
    );
  }

  #[test]
  fn stay_awake_guard_deletes_previously_absent_android_setting() {
    let settings = FakeDeviceSettings::absent();
    let calls = Rc::clone(&settings.calls);

    let mut guard = StayAwakeGuard::enable(Box::new(settings)).unwrap();
    guard.restore().unwrap();

    assert_eq!(
      calls.borrow().as_slice(),
      [
        SettingsCall::Get(STAY_AWAKE_SETTING.to_string()),
        SettingsCall::Put(
          STAY_AWAKE_SETTING.to_string(),
          STAY_AWAKE_WHILE_USB_CONNECTED.to_string(),
        ),
        SettingsCall::Delete(STAY_AWAKE_SETTING.to_string()),
      ]
    );
  }

  #[test]
  fn skips_audio_command_when_audio_is_disabled() {
    let mut config = Config::default();
    config.scrcpy.audio_enabled = false;

    assert!(audio_command_parts(&config).is_none());
  }

  #[test]
  fn swipe_activation_waits_until_outward_threshold() {
    let mut activation = SwipeActivation::new(Edge::Right, 24);

    assert_eq!(
      activation.update(PointerEvent::Motion {
        time: 0,
        dx: 10.0,
        dy: 0.0,
      }),
      SwipeActivationDecision::Wait,
    );
    assert_eq!(
      activation.update(PointerEvent::Motion {
        time: 0,
        dx: 13.0,
        dy: 0.0,
      }),
      SwipeActivationDecision::Wait,
    );
    assert_eq!(
      activation.update(PointerEvent::Motion {
        time: 0,
        dx: 1.0,
        dy: 0.0,
      }),
      SwipeActivationDecision::Activate,
    );
  }

  #[test]
  fn swipe_activation_releases_when_user_moves_back_inward() {
    let mut activation = SwipeActivation::new(Edge::Right, 24);

    assert_eq!(
      activation.update(PointerEvent::Motion {
        time: 0,
        dx: 8.0,
        dy: 0.0,
      }),
      SwipeActivationDecision::Wait,
    );
    assert_eq!(
      activation.update(PointerEvent::Motion {
        time: 0,
        dx: -24.0,
        dy: 0.0,
      }),
      SwipeActivationDecision::Release,
    );
  }

  #[test]
  fn swipe_activation_uses_edge_direction() {
    let mut left = SwipeActivation::new(Edge::Left, 4);
    let mut top = SwipeActivation::new(Edge::Top, 4);
    let mut bottom = SwipeActivation::new(Edge::Bottom, 4);

    assert_eq!(
      left.update(PointerEvent::Motion {
        time: 0,
        dx: -4.0,
        dy: 0.0,
      }),
      SwipeActivationDecision::Activate,
    );
    assert_eq!(
      top.update(PointerEvent::Motion {
        time: 0,
        dx: 0.0,
        dy: -4.0,
      }),
      SwipeActivationDecision::Activate,
    );
    assert_eq!(
      bottom.update(PointerEvent::Motion {
        time: 0,
        dx: 0.0,
        dy: 4.0,
      }),
      SwipeActivationDecision::Activate,
    );
  }

  #[test]
  fn enters_android_near_opposite_side_of_host_edge() {
    let bounds = VirtualAndroidBounds {
      width: 100,
      height: 200,
    };

    assert_eq!(entry_position(Edge::Right, bounds, 4), (3, 100));
    assert_eq!(entry_position(Edge::Left, bounds, 4), (96, 100));
    assert_eq!(entry_position(Edge::Bottom, bounds, 4), (50, 3));
    assert_eq!(entry_position(Edge::Top, bounds, 4), (50, 196));
  }

  #[test]
  fn homes_pointer_to_host_adjacent_edge() {
    let bounds = VirtualAndroidBounds {
      width: 100,
      height: 200,
    };

    let mut right = VirtualAndroidPointer::new(Edge::Right, bounds, 4);
    assert_eq!(right.home(), (-100, 0));
    assert_eq!(right.x, 0);

    let mut left = VirtualAndroidPointer::new(Edge::Left, bounds, 4);
    assert_eq!(left.home(), (100, 0));
    assert_eq!(left.x, 99);

    let mut bottom = VirtualAndroidPointer::new(Edge::Bottom, bounds, 4);
    assert_eq!(bottom.home(), (0, -200));
    assert_eq!(bottom.y, 0);

    let mut top = VirtualAndroidPointer::new(Edge::Top, bounds, 4);
    assert_eq!(top.home(), (0, 200));
    assert_eq!(top.y, 199);
  }

  #[test]
  fn releases_from_android_right_edge_after_crossing_back_left() {
    let config = Config {
      android_edge: Edge::Right,
      android_width: Some(100),
      android_height: Some(200),
      release_pixels: 4,
      ..Config::default()
    };
    let mut pointer = VirtualAndroidPointer::new(
      config.android_edge,
      VirtualAndroidBounds {
        width: config.android_width.unwrap(),
        height: config.android_height.unwrap(),
      },
      config.release_pixels,
    );

    assert!(!pointer.update(20, 0));
    assert!(!pointer.update(-19, 0));
    assert!(pointer.update(-1, 0));
  }

  #[test]
  fn releases_from_android_left_edge_after_crossing_back_right() {
    let config = Config {
      android_edge: Edge::Left,
      android_width: Some(100),
      android_height: Some(200),
      release_pixels: 4,
      ..Config::default()
    };
    let mut pointer = VirtualAndroidPointer::new(
      config.android_edge,
      VirtualAndroidBounds {
        width: config.android_width.unwrap(),
        height: config.android_height.unwrap(),
      },
      config.release_pixels,
    );

    assert!(!pointer.update(-20, 0));
    assert!(!pointer.update(19, 0));
    assert!(pointer.update(1, 0));
  }

  #[test]
  fn releases_from_android_bottom_edge_after_crossing_back_up() {
    let config = Config {
      android_edge: Edge::Bottom,
      android_width: Some(100),
      android_height: Some(200),
      release_pixels: 4,
      ..Config::default()
    };
    let mut pointer = VirtualAndroidPointer::new(
      config.android_edge,
      VirtualAndroidBounds {
        width: config.android_width.unwrap(),
        height: config.android_height.unwrap(),
      },
      config.release_pixels,
    );

    assert!(!pointer.update(0, 20));
    assert!(!pointer.update(0, -19));
    assert!(pointer.update(0, -1));
  }

  #[test]
  fn releases_from_android_top_edge_after_crossing_back_down() {
    let config = Config {
      android_edge: Edge::Top,
      android_width: Some(100),
      android_height: Some(200),
      release_pixels: 4,
      ..Config::default()
    };
    let mut pointer = VirtualAndroidPointer::new(
      config.android_edge,
      VirtualAndroidBounds {
        width: config.android_width.unwrap(),
        height: config.android_height.unwrap(),
      },
      config.release_pixels,
    );

    assert!(!pointer.update(0, -20));
    assert!(!pointer.update(0, 19));
    assert!(pointer.update(0, 1));
  }

  #[test]
  fn does_not_release_before_pointer_enters_android_interior() {
    let config = Config {
      android_edge: Edge::Right,
      android_width: Some(100),
      android_height: Some(200),
      release_pixels: 4,
      ..Config::default()
    };
    let mut pointer = VirtualAndroidPointer::new(
      config.android_edge,
      VirtualAndroidBounds {
        width: config.android_width.unwrap(),
        height: config.android_height.unwrap(),
      },
      config.release_pixels,
    );

    assert!(!pointer.update(-10, 0));
    assert!(!pointer.update(0, 0));
  }

  #[test]
  fn parses_adb_wm_physical_size() {
    assert_eq!(
      parse_wm_size("Physical size: 1440x3120\n"),
      Some(VirtualAndroidBounds {
        width: 1440,
        height: 3120,
      }),
    );
  }

  #[test]
  fn rejects_invalid_adb_wm_size() {
    assert_eq!(parse_wm_size("Physical size: 0x2400\n"), None);
  }

  #[tokio::test(flavor = "current_thread")]
  async fn runtime_releases_capture_when_android_focus_returns_to_host() {
    let mut config = Config {
      activation_pixels: 1,
      android_width: Some(100),
      android_height: Some(200),
      release_pixels: 4,
      ..Config::default()
    };
    config.scrcpy.audio_enabled = false;
    let session_config = config.clone();
    let runtime = Runtime::new(config);
    let releases = Rc::new(Cell::new(0));
    let starts = Rc::new(Cell::new(0));
    let stops = Rc::new(Cell::new(0));
    let moves = Rc::new(RefCell::new(Vec::new()));
    let mut capture = FakeCapture {
      events: VecDeque::from([
        Ok((ANDROID_CAPTURE_HANDLE, CaptureEvent::Begin)),
        Ok((
          ANDROID_CAPTURE_HANDLE,
          CaptureEvent::Input(Event::Pointer(PointerEvent::Motion {
            time: 0,
            dx: 10.0,
            dy: 0.0,
          })),
        )),
        Ok((
          ANDROID_CAPTURE_HANDLE,
          CaptureEvent::Input(Event::Pointer(PointerEvent::Motion {
            time: 0,
            dx: -10.0,
            dy: 0.0,
          })),
        )),
      ]),
      releases: Rc::clone(&releases),
    };

    runtime
      .run_capture_loop(&mut capture, || {
        starts.set(starts.get() + 1);
        std::future::ready(Ok(FakeSession {
          pointer: VirtualAndroidPointer::new(
            session_config.android_edge,
            VirtualAndroidBounds {
              width: session_config.android_width.unwrap(),
              height: session_config.android_height.unwrap(),
            },
            session_config.release_pixels,
          ),
          stops: Rc::clone(&stops),
          moves: Rc::clone(&moves),
          fail_stop: false,
        }))
      })
      .await
      .unwrap();

    assert_eq!(starts.get(), 1);
    assert_eq!(stops.get(), 1);
    assert_eq!(releases.get(), 1);
    // The first forwarded move homes the cursor to the host-adjacent (left)
    // edge; the second is the triggering motion continuing from there.
    assert_eq!(*moves.borrow(), vec![(-100, 0), (10, 0)]);
  }

  #[tokio::test(flavor = "current_thread")]
  async fn runtime_releases_capture_when_android_focus_cleanup_fails() {
    let mut config = Config {
      activation_pixels: 1,
      android_width: Some(100),
      android_height: Some(200),
      release_pixels: 4,
      ..Config::default()
    };
    config.scrcpy.audio_enabled = false;
    let session_config = config.clone();
    let runtime = Runtime::new(config);
    let releases = Rc::new(Cell::new(0));
    let starts = Rc::new(Cell::new(0));
    let stops = Rc::new(Cell::new(0));
    let moves = Rc::new(RefCell::new(Vec::new()));
    let mut capture = FakeCapture {
      events: VecDeque::from([
        Ok((ANDROID_CAPTURE_HANDLE, CaptureEvent::Begin)),
        Ok((
          ANDROID_CAPTURE_HANDLE,
          CaptureEvent::Input(Event::Pointer(PointerEvent::Motion {
            time: 0,
            dx: 10.0,
            dy: 0.0,
          })),
        )),
        Ok((
          ANDROID_CAPTURE_HANDLE,
          CaptureEvent::Input(Event::Pointer(PointerEvent::Motion {
            time: 0,
            dx: -10.0,
            dy: 0.0,
          })),
        )),
      ]),
      releases: Rc::clone(&releases),
    };

    let error = runtime
      .run_capture_loop(&mut capture, || {
        starts.set(starts.get() + 1);
        std::future::ready(Ok(FakeSession {
          pointer: VirtualAndroidPointer::new(
            session_config.android_edge,
            VirtualAndroidBounds {
              width: session_config.android_width.unwrap(),
              height: session_config.android_height.unwrap(),
            },
            session_config.release_pixels,
          ),
          stops: Rc::clone(&stops),
          moves: Rc::clone(&moves),
          fail_stop: true,
        }))
      })
      .await
      .unwrap_err();

    assert_eq!(starts.get(), 1);
    assert_eq!(stops.get(), 1);
    assert_eq!(releases.get(), 1);
    assert!(error.to_string().contains("focus cleanup failed"));
  }

  struct FakeCapture {
    events: VecDeque<io::Result<(u64, CaptureEvent)>>,
    releases: Rc<Cell<usize>>,
  }

  impl futures_util::Stream for FakeCapture {
    type Item = io::Result<(u64, CaptureEvent)>;

    fn poll_next(self: Pin<&mut Self>, _cx: &mut TaskContext<'_>) -> Poll<Option<Self::Item>> {
      Poll::Ready(self.get_mut().events.pop_front())
    }
  }

  impl CaptureRuntime<io::Error> for FakeCapture {
    async fn release_capture(&mut self) -> Result<()> {
      self.releases.set(self.releases.get() + 1);
      Ok(())
    }
  }

  #[derive(Debug, Eq, PartialEq)]
  enum SettingsCall {
    Get(String),
    Put(String, String),
    Delete(String),
  }

  struct FakeDeviceSettings {
    previous_value: Option<String>,
    calls: Rc<RefCell<Vec<SettingsCall>>>,
  }

  impl FakeDeviceSettings {
    fn new(previous_value: &str) -> Self {
      Self {
        previous_value: Some(previous_value.to_string()),
        calls: Rc::new(RefCell::new(Vec::new())),
      }
    }

    fn absent() -> Self {
      Self {
        previous_value: None,
        calls: Rc::new(RefCell::new(Vec::new())),
      }
    }
  }

  impl DeviceSettings for FakeDeviceSettings {
    fn get_global_setting(&self, name: &str) -> Result<Option<String>> {
      self
        .calls
        .borrow_mut()
        .push(SettingsCall::Get(name.to_string()));
      Ok(self.previous_value.clone())
    }

    fn put_global_setting(&self, name: &str, value: &str) -> Result<()> {
      self
        .calls
        .borrow_mut()
        .push(SettingsCall::Put(name.to_string(), value.to_string()));
      Ok(())
    }

    fn delete_global_setting(&self, name: &str) -> Result<()> {
      self
        .calls
        .borrow_mut()
        .push(SettingsCall::Delete(name.to_string()));
      Ok(())
    }
  }

  struct FakeSession {
    pointer: VirtualAndroidPointer,
    stops: Rc<Cell<usize>>,
    moves: Rc<RefCell<Vec<(i32, i32)>>>,
    fail_stop: bool,
  }

  impl FocusSession for FakeSession {
    fn pointer_mut(&mut self) -> &mut VirtualAndroidPointer {
      &mut self.pointer
    }

    fn move_mouse(&mut self, dx: i32, dy: i32) -> Result<()> {
      self.moves.borrow_mut().push((dx, dy));
      Ok(())
    }

    fn set_mouse_button(&mut self, _button: MouseButton, _pressed: bool) -> Result<()> {
      Ok(())
    }

    fn scroll_mouse(&mut self, _hscroll: i32, _vscroll: i32) -> Result<()> {
      Ok(())
    }

    fn set_key(&mut self, _linux_key: u32, _pressed: bool) -> Result<()> {
      Ok(())
    }

    fn stop(&mut self) -> Result<()> {
      self.stops.set(self.stops.get() + 1);
      if self.fail_stop {
        bail!("focus cleanup failed");
      }
      Ok(())
    }
  }
}
