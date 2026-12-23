//! Video recording commands (VID-024): `record.start`, `record.pause`,
//! `record.resume`, `record.stop`, `record.cancel` and `record.status`, over the engine
//! of `xs-video`. One recording at a time. While it runs, the icon's menu starts with
//! Stop recording (VID-020) and, when automation started it, a notification says so
//! (APP-032). The file goes to the library's month folder (VID-054).

use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use xs_core::i18n::tr;
use xs_core::{CommandError, CommandResult, Context, Core, ErrorCode, Lang, Source};
use xs_video::{Area, MaxSize, Quality, Recorder, State};

use crate::{monitors, platform, Rect};

struct Running {
    recorder: Recorder,
    source: Value,
    path: PathBuf,
    /// The area recorded (virtual-screen pixels), for its border and bar.
    rect: Rect,
    /// Open in the editor when it stops (VID-052).
    open: bool,
    /// What Restart goes back to (VID-014).
    again: Ready,
    /// When Record was pressed or the countdown ended (VID-030).
    pressed: std::time::Instant,
    /// Its name in the recovery folder (VID-022).
    rid: String,
    /// When it started, for its capture details (VID-054).
    started_at: chrono::DateTime<chrono::Local>,
    /// The apps in front while it records (VID-054).
    apps: crate::rec_apps::AppWatch,
}

/// Open in (VID-052): `open` is `editor` or `none`; without it, the Video tab says, and
/// automation never opens windows unless asked (APP-030).
fn opens_editor(core: &Core, source: Source, p: &Value) -> bool {
    match p.get("open").and_then(Value::as_str) {
        Some(o) => o == "editor",
        None => !source.is_automation() && crate::panel::load(core).video.open == "editor",
    }
}

/// An area chosen and waiting for Record (the *Ready* state, VID-002).
#[derive(Clone)]
struct Ready {
    rect: Rect,
    scale: f64,
    source: Value,
    /// Stops by itself after this long (the Video tab's timer, VID-015).
    limit: Option<Duration>,
    /// The window followed (VID-005).
    window: Option<u32>,
    /// Open in the editor when it stops (VID-052).
    open: bool,
}

#[derive(Default)]
pub struct Recording {
    current: Mutex<Option<Running>>,
    ready: Mutex<Option<Ready>>,
    /// The countdown runs (VID-008).
    counting: std::sync::atomic::AtomicBool,
    /// Recordings being written in the recovery folder, from before their engine
    /// starts until they end: Recover work leaves them alone (VID-022).
    live: Mutex<Vec<String>>,
    /// The computer kept awake while the bar shows (VID-021).
    awake: Mutex<Option<xs_video::StayAwake>>,
    /// The recording paused because the computer went to sleep (VID-021).
    slept: std::sync::atomic::AtomicBool,
    /// The meters of Ready (VID-011): the sound measured, never kept.
    meter: Mutex<Option<xs_video::Meter>>,
    /// The inputs, looked at again every 2 s (VID-043).
    inputs: Mutex<Option<(Instant, Inputs)>>,
    /// The system's privacy blocks the microphone (VID-077), looked at every 2 s.
    mic_blocked: Mutex<Option<(Instant, bool)>>,
}

/// The sound inputs that are on, and the default one's id.
type Inputs = (Vec<xs_video::Input>, Option<String>);

fn service(core: &Core) -> Arc<Recording> {
    core.service(Recording::default)
}

fn not_recording(lang: Lang) -> CommandError {
    CommandError::new(ErrorCode::NotFound, tr(lang, "errors.not_recording", &[]))
        .with_details(json!({ "reason": "not_recording" }))
}

/// Whether a recording runs (for the icon's clock and menu).
pub fn running(core: &Core) -> bool {
    service(core).current.lock().unwrap().is_some()
}

/// The recording bar and the area's border: shown with `Some(state)`, gone with
/// `None` (VID-011, VID-020).
fn bar(core: &Core, state: Option<Value>) {
    // VID-021: awake while the bar shows: Ready, the countdown, recording, paused.
    {
        let svc = service(core);
        let mut awake = svc.awake.lock().unwrap();
        if state.is_none() {
            *awake = None;
        } else if awake.is_none() {
            *awake = xs_video::stay_awake();
        }
    }
    // The camera follows the bar (VID-031): open while it shows, let go when it closes.
    crate::rec_camera::sync(core, state.as_ref());
    core.host().recording_bar(state);
}

/// Runs `f` on the recording under way, if any.
pub(crate) fn with_recorder(core: &Core, f: impl FnOnce(&Recorder)) {
    if let Some(r) = service(core).current.lock().unwrap().as_ref() {
        f(&r.recorder);
    }
}

/// It is recording now (not paused): devices are not changed then (VID-011).
pub(crate) fn recording_now(core: &Core) -> bool {
    service(core)
        .current
        .lock()
        .unwrap()
        .as_ref()
        .is_some_and(|r| r.recorder.state() == State::Recording)
}

/// The scale of the area's monitor, Ready's or the recording's.
pub(crate) fn area_scale(core: &Core) -> f64 {
    let svc = service(core);
    let ready = svc.ready.lock().unwrap().as_ref().map(|r| r.scale);
    ready
        .or_else(|| svc.current.lock().unwrap().as_ref().map(|r| r.again.scale))
        .unwrap_or(1.0)
}

/// The bar and the camera again, after a change of the settings that show there.
pub(crate) fn refresh(core: &Core) {
    let state = status(core);
    if state["status"] != "idle" {
        bar(core, Some(state));
    }
}

/// The computer goes to sleep, or wakes, during a recording (VID-021): it pauses; on
/// waking the bar shows it paused, and a notice says why.
pub fn power_changed(core: &Core, resumed: bool) {
    use std::sync::atomic::Ordering;
    let svc = service(core);
    if !resumed {
        let current = svc.current.lock().unwrap();
        if let Some(r) = current
            .as_ref()
            .filter(|r| r.recorder.state() == State::Recording)
        {
            r.recorder.pause();
            svc.slept.store(true, Ordering::SeqCst);
            tracing::info!("recording paused: the computer is going to sleep");
        }
        return;
    }
    if !svc.slept.swap(false, Ordering::SeqCst) {
        return;
    }
    let status = svc.current.lock().unwrap().as_ref().map(status_of);
    if let Some(status) = status {
        bar(core, Some(status));
        let lang = core.lang();
        core.host().notify(
            "problems",
            &tr(lang, "app.name", &[]),
            &tr(lang, "notify.recording_slept", &[]),
        );
    }
}

/// Over narrated slides only the pointer's effects (VID-072): the keys would show the
/// slides' own keys (→, Page Down…).
fn pointer_only(mut fx: xs_video::effects::Effects) -> xs_video::effects::Effects {
    fx.keys = None;
    fx
}

/// The effects of a recording: of the screen, all; of slides, the pointer's.
fn effects_for(core: &Core, slides: bool) -> xs_video::effects::Effects {
    if slides {
        pointer_only(effects(core))
    } else {
        effects(core)
    }
}

/// The cursor and keyboard effects as the settings say (VID-045 to VID-047).
pub fn effects(core: &Core) -> xs_video::effects::Effects {
    use xs_video::effects::*;
    let s = &core.settings;
    let text = |k: &str| {
        s.get(k)
            .and_then(|v| v.as_str().map(String::from))
            .unwrap_or_default()
    };
    let number = |k: &str, d: f64| s.get(k).and_then(|v| v.as_f64()).unwrap_or(d);
    let color = |k: &str, d: Rgb| parse_color(&text(k)).unwrap_or(d);
    let highlight = s.get_bool("video.highlight").then(|| Highlight {
        color: color("video.highlightColor", [255, 208, 0]),
        diameter: number("video.highlightSize", 48.0) as f32,
        opacity: number("video.highlightOpacity", 40.0) as f32 / 100.0,
        ring: text("video.highlightShape") == "ring",
    });
    let clicks = s.get_bool("video.clicks").then(|| {
        let primary = color("video.clickColor", [47, 111, 222]);
        Clicks {
            primary,
            secondary: if s.get_bool("video.clickSameColor") {
                primary
            } else {
                color("video.clickColorSecondary", [242, 140, 40])
            },
            diameter: match text("video.clickSize").as_str() {
                "small" => 40.0,
                "large" => 96.0,
                _ => 64.0,
            },
        }
    });
    let keys = s.get_bool("video.keys").then(|| Keys {
        all: text("video.keysWhich") == "all",
        place: match text("video.keysPlace").as_str() {
            "left" => KeyPlace::Left,
            "right" => KeyPlace::Right,
            _ => KeyPlace::Center,
        },
        size: match text("video.keysSize").as_str() {
            "small" => 14.0,
            "large" => 26.0,
            _ => 18.0,
        },
        hidden: own_shortcuts(core),
    });
    Effects {
        highlight,
        clicks,
        keys,
    }
}

/// The recording's own shortcuts, never shown as keys pressed (VID-047).
fn own_shortcuts(core: &Core) -> Vec<String> {
    let platform = core.shortcuts.platform();
    core.shortcuts
        .bindings(core.profile())
        .into_iter()
        .filter(|(slot, _)| slot.command.starts_with("record."))
        .map(|(_, acc)| xs_video::effects::normalize(&acc.display(platform)))
        .collect()
}

/// Stores a setting and, when it changes, tells the windows (the panel's Video tab
/// shows the same switches).
fn store(core: &Core, ctx: &Context, key: &str, value: Value) -> Result<(), CommandError> {
    if core.settings.set(key, value.clone(), ctx.source, ctx.lang)? {
        core.setting_changed(key, &value);
    }
    Ok(())
}

/// `record.effects` (VID-045 to VID-047): switches the cursor and keyboard effects,
/// also while recording; they stay as the settings for the next recordings. A colour
/// switches its effect on (VID-045), and the pointer's effects switch the pointer on
/// (VID-044).
pub fn set_effects(core: &Core, ctx: &Context, p: &Value) -> CommandResult {
    let put = |key: &str, value: Value| store(core, ctx, key, value);
    for (param, key, effect) in [
        ("highlightColor", "video.highlightColor", "video.highlight"),
        ("clickColor", "video.clickColor", "video.clicks"),
    ] {
        if let Some(color) = p.get(param).filter(|v| v.is_string()) {
            put(key, color.clone())?;
            put(effect, json!(true))?;
        }
    }
    for (param, key) in [
        ("highlight", "video.highlight"),
        ("clicks", "video.clicks"),
        ("keys", "video.keys"),
    ] {
        if let Some(v) = p.get(param).and_then(Value::as_bool) {
            put(key, json!(v))?;
        }
    }
    let pointer_fx = ["highlight", "clicks", "highlightColor", "clickColor"]
        .iter()
        .any(|k| p.get(*k).is_some_and(|v| v != &json!(false)));
    let fx = effects(core);
    let svc = service(core);
    let current = svc.current.lock().unwrap();
    if pointer_fx {
        put("video.cursor", json!(true))?;
        if let Some(r) = current.as_ref() {
            r.recorder.set_cursor(true);
        }
    }
    if let Some(r) = current.as_ref() {
        let slides = r.source["type"] == "slides";
        r.recorder.set_effects(if slides {
            pointer_only(fx.clone())
        } else {
            fx.clone()
        });
    }
    drop(current);
    let state = status(core);
    if state["status"] != "idle" {
        bar(core, Some(state.clone()));
    }
    Ok(json!({
        "highlight": fx.highlight.is_some(),
        "clicks": fx.clicks.is_some(),
        "keys": fx.keys.is_some(),
        "cursor": core.settings.get_bool("video.cursor"),
    }))
}

/// The video size an area gives, as the settings say (VID-028).
fn planned(core: &Core, rect: Rect, scale: f64) -> (u32, u32) {
    let max = core
        .settings
        .get("video.maxSize")
        .and_then(|v| v.as_str().and_then(MaxSize::parse))
        .unwrap_or(MaxSize::ReduceHighDensity);
    xs_video::video_size(rect.width, rect.height, scale, max)
}

/// `record.video` (VID-002): during a recording it stops it; otherwise the area is
/// chosen on screen (or, with `selection: fullscreen`, the monitor under the pointer,
/// VID-004) and the recording waits, Ready, for Record on its bar.
pub fn video(core: &Arc<Core>, ctx: &Context, p: &Value) -> CommandResult {
    if running(core) {
        return stop(core, ctx);
    }
    if crate::steps_rec::running(core) {
        return Err(CommandError::new(
            ErrorCode::Busy,
            tr(ctx.lang, "errors.steps_busy", &[]),
        ));
    }
    let svc = service(core);
    if let Some(r) = svc.ready.lock().unwrap().clone() {
        // Already Ready: show its bar again.
        bar(core, Some(ready_state(core, &r)));
        return Ok(ready_state(core, &r));
    }
    // Repeat last capture repeats this video capture with its settings (VID-002,
    // CAP-007); an area chosen in the universal capture is chosen again.
    let mut again = p.clone();
    if let Some(o) = again.as_object_mut() {
        o.remove("area");
    }
    core.remember(
        crate::LAST_KEY,
        json!({ "command": "record.video", "params": again }),
    );
    let limit = p
        .get("limit")
        .and_then(Value::as_f64)
        .filter(|s| *s > 0.0)
        .map(Duration::from_secs_f64);
    if p.get("selection").and_then(Value::as_str) == Some("window") {
        // A window chosen on screen, followed while it moves (VID-005).
        let id = crate::interactive::pick_window(core, ctx)?;
        let (rect, scale, source) = window_area(id, ctx.lang)?;
        let r = Ready {
            rect,
            scale,
            source,
            limit,
            window: Some(id),
            open: opens_editor(core, ctx.source, p),
        };
        *svc.ready.lock().unwrap() = Some(r.clone());
        warm(core, &r);
        let state = ready_state(core, &r);
        bar(core, Some(state.clone()));
        tell(core, ctx.source, "record.ready", state.clone());
        return start_at_once(core, ctx, state);
    }
    // An area already chosen (the universal capture's Video, VID-002): Ready at once.
    if let Some(a) = p.get("area").filter(|a| a.is_object()) {
        let num = |k: &str| a.get(k).and_then(Value::as_f64).map(|v| v.round());
        let (Some(x), Some(y), Some(w), Some(h)) = (num("x"), num("y"), num("width"), num("height")) else {
            return Err(CommandError::new(
                ErrorCode::InvalidParams,
                tr(
                    ctx.lang,
                    "errors.invalid_param",
                    &[("param", "area"), ("reason", "x, y, width and height")],
                ),
            ));
        };
        let rect = Rect {
            x: x as i32,
            y: y as i32,
            width: w.max(0.0) as u32,
            height: h.max(0.0) as u32,
        };
        if rect.width < xs_video::MIN_AREA || rect.height < xs_video::MIN_AREA {
            return Err(CommandError::new(
                ErrorCode::InvalidParams,
                tr(ctx.lang, "errors.record_too_small", &[]),
            ));
        }
        let scale = monitor_of(rect).map_or(1.0, |(_, s)| s);
        let r = Ready {
            rect,
            scale,
            source: json!({ "type": "region", "rect": rect }),
            limit,
            window: None,
            open: opens_editor(core, ctx.source, p),
        };
        *svc.ready.lock().unwrap() = Some(r.clone());
        warm(core, &r);
        let state = ready_state(core, &r);
        bar(core, Some(state.clone()));
        tell(core, ctx.source, "record.ready", state.clone());
        return start_at_once(core, ctx, state);
    }
    if p.get("selection").and_then(Value::as_str) == Some("fullscreen") {
        // The Video tab's Monitor (VID-004): under the pointer unless it says another.
        let monitor = p.get("monitor").cloned().unwrap_or(json!("pointer"));
        let (rect, scale, source) = area(&json!({ "source": "screen", "monitor": monitor }), ctx.lang)?;
        let r = Ready {
            rect,
            scale,
            source,
            limit,
            window: None,
            open: opens_editor(core, ctx.source, p),
        };
        *svc.ready.lock().unwrap() = Some(r.clone());
        warm(core, &r);
        let state = ready_state(core, &r);
        bar(core, Some(state.clone()));
        tell(core, ctx.source, "record.ready", state.clone());
        return start_at_once(core, ctx, state);
    }
    // The screen stays live while the area is chosen (VID-002).
    let (monitor, rect) = crate::interactive::pick_area(core, ctx, true)?;
    if rect.width < xs_video::MIN_AREA || rect.height < xs_video::MIN_AREA {
        return Err(CommandError::new(
            ErrorCode::InvalidParams,
            tr(ctx.lang, "errors.record_too_small", &[]),
        ));
    }
    let r = Ready {
        rect,
        scale: monitor.scale as f64,
        source: json!({ "type": "region", "rect": rect }),
        limit,
        window: None,
        open: opens_editor(core, ctx.source, p),
    };
    *svc.ready.lock().unwrap() = Some(r.clone());
    warm(core, &r);
    let state = ready_state(core, &r);
    bar(core, Some(state.clone()));
    tell(core, ctx.source, "record.ready", state.clone());
    start_at_once(core, ctx, state)
}

/// The inputs now, at most 2 s old (VID-043: they follow what is plugged in).
fn inputs(core: &Core) -> Inputs {
    let svc = service(core);
    let mut cache = svc.inputs.lock().unwrap();
    match cache.as_ref() {
        Some((at, list)) if at.elapsed() < Duration::from_secs(2) => list.clone(),
        _ => {
            let list = xs_video::inputs().unwrap_or_default();
            *cache = Some((Instant::now(), list.clone()));
            list
        }
    }
}

/// Whether the system's privacy settings block the microphone (VID-077), at most 2 s old.
fn mic_blocked(core: &Core) -> bool {
    let svc = service(core);
    let mut cache = svc.mic_blocked.lock().unwrap();
    match *cache {
        Some((at, blocked)) if at.elapsed() < Duration::from_secs(2) => blocked,
        _ => {
            let blocked = core.host().permissions().iter().any(|p| {
                p.permission == xs_core::host::Permission::Microphone
                    && p.state == xs_core::host::PermissionState::Denied
            });
            *cache = Some((Instant::now(), blocked));
            blocked
        }
    }
}

/// The microphone a recording takes (VID-039): asked for in `p`, or as the settings
/// say; its device and automatic level from the settings. A device that is not
/// plugged in gives the system's default (VID-043).
fn microphone_of(core: &Core, p: &Value) -> Option<xs_video::Microphone> {
    let on = p
        .get("microphone")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| core.settings.get_bool("video.microphone"));
    on.then(|| {
        let device = p
            .get("microphoneDevice")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| core.settings.get_str("video.microphoneDevice"));
        let (list, _) = inputs(core);
        xs_video::Microphone {
            device: Some(device).filter(|d| !d.is_empty() && list.iter().any(|i| &i.id == d)),
            auto_level: core.settings.get_bool("video.microphoneAutoLevel"),
            denoise: core.settings.get_bool("video.noiseReduction"),
        }
    })
}

/// The microphone to listen to while it is off, for a voice (VID-019): only with the
/// warning on, and never stored (APP-054).
fn listened(core: &Core) -> Option<xs_video::Microphone> {
    if !core.settings.get_bool("video.mutedMicAlert") || mic_blocked(core) {
        return None;
    }
    microphone_of(core, &json!({ "microphone": true }))
}

/// The meters and what the warnings need (VID-011, VID-019, VID-043).
fn levels_json(core: &Core, l: xs_video::mix::Levels, mic_on: bool, system_on: bool, track: bool) -> Value {
    let (list, default) = inputs(core);
    let chosen = core.settings.get_str("video.microphoneDevice");
    let missing = !chosen.is_empty() && !list.iter().any(|i| i.id == chosen);
    let using = if chosen.is_empty() || missing {
        default
    } else {
        Some(chosen)
    };
    let input = using.and_then(|id| list.iter().find(|i| i.id == id));
    let mic = l.microphone.unwrap_or_default();
    let system = l.system.unwrap_or_default();
    let round = |v: f32| (v as f64 * 100.0).round() / 100.0;
    json!({
        "microphone": {
            "on": mic_on,
            "level": round(mic.level),
            "clip": mic.clip,
            "quietSeconds": round(mic.quiet_seconds),
            "muted": l.microphone_muted,
            "device": input.map(|i| i.name.clone()),
            "wireless": input.is_some_and(|i| i.wireless),
            "missing": missing,
            "none": list.is_empty(),
            "blocked": mic_on && mic_blocked(core),
            // Someone talks while it is off (VID-019).
            "talking": !mic_on && l.talking,
        },
        "systemAudio": { "on": system_on, "level": round(system.level), "clip": system.clip },
        "track": track,
        // The camera (VID-011, VID-038).
        "camera": crate::rec_camera::status(core),
    })
}

/// `record.level` (VID-011, VID-019, VID-039, VID-040): the meters now, in Ready too
/// (the sound is measured to try it, never kept: APP-054) and while recording.
pub fn level(core: &Core) -> Value {
    let svc = service(core);
    let recording = svc.current.lock().unwrap().as_ref().map(|r| {
        (
            r.recorder.levels(),
            r.recorder.microphone().is_some(),
            r.recorder.system_audio(),
            r.recorder.audio,
            r.recorder.state() == State::Paused,
        )
    });
    if let Some((mut l, mic_on, system_on, track, paused)) = recording {
        // The microphone off: listened to for a voice, apart from the recording.
        let listen = (!mic_on && track).then(|| listened(core)).flatten();
        let mut meter = svc.meter.lock().unwrap();
        match listen {
            Some(m) => {
                let stale = meter
                    .as_ref()
                    .is_none_or(|x| !x.running() || !x.listening || x.microphone.as_ref() != Some(&m));
                if stale {
                    *meter = Some(xs_video::Meter::start(Some(m), false, true));
                }
                l.talking = meter.as_ref().is_some_and(|x| x.levels().talking);
            }
            None => *meter = None,
        }
        drop(meter);
        let mut v = levels_json(core, l, mic_on, system_on, track);
        v["status"] = json!(if paused { "paused" } else { "recording" });
        return v;
    }
    // Ready, or the slides mode waiting to record (VID-072).
    let ready = svc.ready.lock().unwrap().is_some() || crate::slides_mode::active(core);
    let mut meter = svc.meter.lock().unwrap();
    if !ready {
        *meter = None;
        return json!({ "status": "idle" });
    }
    let mic = microphone_of(core, &json!({}));
    let system = core.settings.get_bool("video.systemAudio");
    // Off, the microphone is still listened to for a voice (VID-019).
    let (measured, listening) = match &mic {
        Some(m) => (Some(m.clone()), false),
        None => (listened(core), true),
    };
    let stale = meter.as_ref().is_none_or(|m| {
        !m.running() || m.microphone != measured || m.system_audio != system || m.listening != listening
    });
    if stale {
        *meter = (measured.is_some() || system)
            .then(|| xs_video::Meter::start(measured.clone(), system, listening && measured.is_some()));
    }
    let l = meter.as_ref().map(|m| m.levels()).unwrap_or_default();
    drop(meter);
    let mut v = levels_json(core, l, mic.is_some(), system, true);
    v["status"] = json!("ready");
    v
}

/// The names of the microphone's and the system's sound tracks (VID-042).
pub fn track_names(lang: Lang) -> [String; 2] {
    [
        tr(lang, "ui.video.track_microphone", &[]),
        tr(lang, "ui.video.track_system", &[]),
    ]
}

/// `record.sound` (VID-011, VID-039, VID-040): the system's sound and the microphone
/// (on or off, its device, its automatic level), as the settings for the next
/// recordings and, while recording, from now on. The microphone's device changes
/// only in Ready or paused, so the voice is not cut.
pub fn sound(core: &Core, ctx: &Context, p: &Value) -> CommandResult {
    let lang = ctx.lang;
    let svc = service(core);
    let current = svc.current.lock().unwrap();
    if let Some(r) = current.as_ref() {
        if p.get("microphoneDevice").is_some() && r.recorder.state() == State::Recording {
            return Err(CommandError::new(
                ErrorCode::Busy,
                tr(lang, "errors.mic_device_recording", &[]),
            ));
        }
        let switches_on = ["systemAudio", "microphone"]
            .iter()
            .any(|k| p.get(*k) == Some(&json!(true)));
        if switches_on && !r.recorder.audio {
            return Err(CommandError::new(
                ErrorCode::Busy,
                tr(lang, "errors.no_sound_track", &[]),
            ));
        }
    }
    for (param, key) in [
        ("systemAudio", "video.systemAudio"),
        ("microphone", "video.microphone"),
        ("microphoneAutoLevel", "video.microphoneAutoLevel"),
        ("noiseReduction", "video.noiseReduction"),
    ] {
        if let Some(v) = p.get(param).and_then(Value::as_bool) {
            store(core, ctx, key, json!(v))?;
        }
    }
    if let Some(d) = p.get("microphoneDevice").and_then(Value::as_str) {
        store(core, ctx, "video.microphoneDevice", json!(d))?;
    }
    if let Some(r) = current.as_ref() {
        r.recorder
            .set_system_audio(core.settings.get_bool("video.systemAudio"));
        r.recorder.set_microphone(microphone_of(core, &json!({})));
    }
    drop(current);
    let state = status(core);
    if state["status"] != "idle" {
        bar(core, Some(state.clone()));
    }
    Ok(json!({
        "systemAudio": core.settings.get_bool("video.systemAudio"),
        "microphone": core.settings.get_bool("video.microphone"),
        "microphoneDevice": core.settings.get_str("video.microphoneDevice"),
        "microphoneAutoLevel": core.settings.get_bool("video.microphoneAutoLevel"),
        "noiseReduction": core.settings.get_bool("video.noiseReduction"),
    }))
}

/// `record.sound_settings` (VID-039, VID-019): the system's sound settings, where the
/// microphone is unmuted and its volume set.
pub fn sound_settings(core: &Core) -> CommandResult {
    let uri = if cfg!(target_os = "macos") {
        "x-apple.systempreferences:com.apple.preference.sound?input"
    } else {
        "ms-settings:sound"
    };
    core.host().open_uri(uri)?;
    Ok(json!({ "uri": uri }))
}

/// `record.devices` (VID-039): the microphones that are on, the default one, and the
/// one chosen.
pub fn devices(core: &Core, ctx: &Context) -> CommandResult {
    let (inputs, default) = xs_video::inputs().map_err(|e| {
        CommandError::new(
            ErrorCode::Internal,
            tr(ctx.lang, "errors.record_failed", &[("reason", &e)]),
        )
    })?;
    Ok(json!({
        "inputs": inputs,
        "default": default,
        "chosen": core.settings.get_str("video.microphoneDevice"),
    }))
}

/// Where recordings are written while they record (VID-022).
pub fn recovery_dir(core: &Core) -> PathBuf {
    core.paths.local_dir.join("recovery").join("video")
}

/// Recording `rid` ended: Recover work may look at what it left.
fn ended(core: &Core, rid: &str) {
    service(core).live.lock().unwrap().retain(|r| r != rid);
}

/// The files of recording `rid` in the recovery folder go.
fn forget_recovery(core: &Core, rid: &str) {
    let dir = recovery_dir(core);
    let video = dir.join(format!("{rid}.mp4"));
    let _ = std::fs::remove_file(xs_video::time_file(&video));
    let _ = std::fs::remove_file(video);
    let _ = std::fs::remove_file(dir.join(format!("{rid}.json")));
}

/// Recordings the app did not finish (VID-022): each becomes an item of Recover
/// work, with its date, length and first frame. One with nothing readable goes. A
/// recording under way, or one already offered, is left alone.
pub fn recover_leftovers(core: &Arc<Core>) {
    let live = service(core).live.lock().unwrap().clone();
    let dir = recovery_dir(core);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return;
    };
    let items = xs_editor::editor(core).recovery_dir();
    let files: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    for path in &files {
        let ext = path.extension().and_then(|x| x.to_str()).unwrap_or_default();
        let Some(rid) = path.file_stem().map(|s| s.to_string_lossy().into_owned()) else {
            continue;
        };
        let video = dir.join(format!("{rid}.mp4"));
        // Once per recording: by its video, or by its notes when it has none.
        let by_notes = ext == "json" && !video.exists();
        if !(ext == "mp4" || by_notes) || live.contains(&rid) || items.join(format!("{rid}.json")).exists() {
            continue;
        }
        let length = video
            .exists()
            .then(|| xs_video::recovered_length(&video))
            .flatten()
            .filter(|l| *l > 0.0);
        let Some(length) = length else {
            forget_recovery(core, &rid);
            continue;
        };
        let meta_file = dir.join(format!("{rid}.json"));
        let meta: Value = std::fs::read(&meta_file)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        let modified = std::fs::metadata(&video)
            .and_then(|m| m.modified())
            .map(chrono::DateTime::<chrono::Utc>::from)
            .unwrap_or_else(|_| chrono::Utc::now());
        let saved_at = meta["started"]
            .as_str()
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .map(|d| d.with_timezone(&chrono::Utc))
            .unwrap_or(modified);
        let target = meta["path"].as_str().map(PathBuf::from);
        let name = target
            .as_ref()
            .and_then(|p| p.file_stem())
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| {
                let local = saved_at.with_timezone(&chrono::Local);
                format!("Video {}", local.format("%Y-%m-%d %H.%M.%S"))
            });
        let entry = xs_editor::recovery::Entry {
            id: rid.clone(),
            name,
            original_path: target,
            kind: "video".into(),
            format: "mp4".into(),
            saved_at,
            video: Some(video.clone()),
            duration: Some((length * 10.0).round() / 10.0),
            thumbnail: thumbnail_of(&video),
            open: meta["open"].as_bool(),
        };
        let _ = std::fs::create_dir_all(&items);
        if xs_editor::recovery::write_entry(&items, &entry).is_ok() {
            let _ = std::fs::remove_file(&meta_file);
            tracing::info!(seconds = length, "a recording cut short is in Recover work");
        }
    }
}

/// The first frame of a video, 160 px wide, as a PNG data URL.
fn thumbnail_of(video: &std::path::Path) -> Option<String> {
    use base64::Engine;
    let (w, h, mut px) = xs_video::frame_at(video, 0.0).ok()?;
    for p in px.as_chunks_mut::<4>().0 {
        p.swap(0, 2);
        p[3] = 255;
    }
    let image = image::RgbaImage::from_raw(w, h, px)?;
    let small = image::imageops::thumbnail(&image, 160, (160 * h / w.max(1)).max(1));
    let mut png = Vec::new();
    small
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .ok()?;
    Some(format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(png)
    ))
}

/// Gets the engine ready while the bar waits for Record (VID-030: the start).
fn warm(core: &Core, r: &Ready) {
    xs_video::warm_up(
        Area {
            x: r.rect.x,
            y: r.rect.y,
            width: r.rect.width,
            height: r.rect.height,
        },
        core.settings.get_bool("video.softwareEncoding"),
    );
}

/// Where XcreenShot notes that it hid the desktop's icons, to show them again even after
/// a crash (VID-018).
const ICONS_KEY: &str = "video.iconsHidden";

/// Hides the desktop's icons for a recording, with the preference (VID-018); only when
/// they were showing, so icons the user hid stay hidden.
fn hide_icons(core: &Core) {
    if !core.settings.get_bool("video.hideDesktopIcons") || core.recall(ICONS_KEY).is_some() {
        return;
    }
    if platform::desktop_icons(false) == Some(true) {
        core.remember(ICONS_KEY, json!(true));
    }
}

/// Shows the icons hidden for a recording, where they were (VID-018).
pub fn restore_icons(core: &Core) {
    if core.recall(ICONS_KEY).is_some() {
        let _ = platform::desktop_icons(true);
        core.forget(ICONS_KEY);
    }
}

/// Start recording without waiting (VID-007): with the preference, Ready goes on to
/// the countdown and the recording by itself, as if Record were pressed.
fn start_at_once(core: &Arc<Core>, ctx: &Context, ready: Value) -> CommandResult {
    // A clean desktop already in Ready, to see the result (VID-018).
    hide_icons(core);
    if !core.settings.get_bool("video.startAtOnce") {
        return Ok(ready);
    }
    // Not by itself when it could not record well (VID-007): with the disk almost full
    // (less than a minute fits) it stays Ready, with its warning on the bar. (A too
    // small area never gets to Ready; Windows asks no screen permission.)
    if ready["minutesFree"].as_u64().is_some_and(|m| m < 1) {
        return Ok(ready);
    }
    start(core, ctx, &json!({}))
}

/// `record.area` (VID-003): while Ready, the area's width and height (and place) as
/// written, or chosen again on screen with the current one selected (`adjust`); inside
/// its monitor and at least 64 × 64. A window's area follows the window instead.
pub fn set_area(core: &Core, ctx: &Context, p: &Value) -> CommandResult {
    let lang = ctx.lang;
    let svc = service(core);
    let Some(mut r) = svc.ready.lock().unwrap().clone() else {
        return Err(CommandError::new(
            ErrorCode::NotRunning,
            tr(lang, "errors.record_not_ready", &[]),
        ));
    };
    if r.window.is_some() {
        return Err(CommandError::new(
            ErrorCode::InvalidParams,
            tr(lang, "errors.record_area_window", &[]),
        ));
    }
    let wanted = if p.get("adjust").and_then(Value::as_bool) == Some(true) {
        // The screen stays live, as when it was chosen (VID-002).
        let (_, rect) = crate::interactive::pick_area_from(core, ctx, true, Some(r.rect))?;
        rect
    } else {
        let num = |k: &str, d: f64| p.get(k).and_then(Value::as_f64).map(f64::round).unwrap_or(d);
        Rect {
            x: num("x", r.rect.x as f64) as i32,
            y: num("y", r.rect.y as f64) as i32,
            width: num("width", r.rect.width as f64).max(0.0) as u32,
            height: num("height", r.rect.height as f64).max(0.0) as u32,
        }
    };
    // Inside the monitor it is on (or was on, when what was written sends it off).
    let home = monitor_of(wanted).or_else(|| monitor_of(r.rect)).map(|(m, _)| m);
    let rect = home.map_or(wanted, |m| inside(wanted, m));
    if rect.width < xs_video::MIN_AREA || rect.height < xs_video::MIN_AREA {
        return Err(CommandError::new(
            ErrorCode::InvalidParams,
            tr(lang, "errors.record_too_small", &[]),
        ));
    }
    r.scale = monitor_of(rect).map_or(r.scale, |(_, s)| s);
    r.rect = rect;
    r.source = json!({ "type": "region", "rect": rect });
    *svc.ready.lock().unwrap() = Some(r.clone());
    let state = ready_state(core, &r);
    bar(core, Some(state.clone()));
    tell(core, ctx.source, "record.ready", state.clone());
    Ok(state)
}

/// `r` inside the monitor `m`: as large as it at the most, moved back in when it sticks
/// out.
fn inside(r: Rect, m: Rect) -> Rect {
    let width = r.width.min(m.width);
    let height = r.height.min(m.height);
    let x = r.x.clamp(m.x, m.x + (m.width - width) as i32);
    let y = r.y.clamp(m.y, m.y + (m.height - height) as i32);
    Rect { x, y, width, height }
}

/// The bar becomes a small pill while recording (VID-016): the area is the whole monitor,
/// there is no other one to put the bar on, and the preference says so.
fn compact(core: &Core, rect: Rect) -> bool {
    if !core.settings.get_bool("video.minimizeControls") {
        return false;
    }
    let Ok(list) = monitors() else { return false };
    list.len() == 1 && list.iter().any(|(_, i)| i.rect == rect)
}

fn ready_state(core: &Core, r: &Ready) -> Value {
    let (width, height) = planned(core, r.rect, r.scale);
    // The summary (VID-006): frames, codec and how long fits on the disk (VID-023),
    // at the most the quality's bit rate writes.
    let quality = core
        .settings
        .get("video.quality")
        .and_then(|v| v.as_str().and_then(Quality::parse))
        .unwrap_or(Quality::High);
    let per_minute = quality.bitrate(width, height) as u64 / 8 * 60;
    let folder = xs_library::library(core).root().to_path_buf();
    let minutes = xs_video::free_space(&folder.join("x"))
        .map(|free| free.saturating_sub(xs_video::MIN_FREE) / per_minute.max(1));
    json!({
        "status": "ready",
        "elapsed": 0.0,
        "source": r.source,
        "area": r.rect,
        "width": width,
        "height": height,
        "fps": quality.fps(),
        "codec": "H.264",
        "minutesFree": minutes,
        // Smaller than the area's pixels (VID-028), and where it goes after (VID-052).
        "reduced": width < r.rect.width || height < r.rect.height,
        "areaWidth": r.rect.width,
        "areaHeight": r.rect.height,
        "open": if r.open { "editor" } else { "none" },
        "cursor": core.settings.get_bool("video.cursor"),
        "clicks": core.settings.get_bool("video.clicks"),
        "systemAudio": core.settings.get_bool("video.systemAudio"),
        "microphone": core.settings.get_bool("video.microphone"),
        "audio": true,
        "limit": r.limit.map(|l| l.as_secs_f64()),
        "compact": compact(core, r.rect),
    })
}

/// `record.toggle` (VID-012, VID-075): Record when Ready, Pause while recording,
/// Resume when paused; with nothing going on, Video capture.
pub fn toggle(core: &Arc<Core>, ctx: &Context) -> CommandResult {
    // Record pressed again during the countdown: it ends now (VID-008).
    if service(core).counting.load(std::sync::atomic::Ordering::Relaxed) {
        core.host().countdown_skip();
        return Ok(json!({ "status": "countdown", "skipped": true }));
    }
    let state = service(core)
        .current
        .lock()
        .unwrap()
        .as_ref()
        .map(|r| r.recorder.state());
    match state {
        Some(State::Recording) => pause(core, ctx, true),
        Some(State::Paused) => pause(core, ctx, false),
        Some(_) => Ok(status(core)),
        None if service(core).ready.lock().unwrap().is_some() => start(core, ctx, &json!({})),
        // The slides mode waiting: Record (VID-072, the same shortcut as the screen's).
        None if crate::slides_mode::active(core) => start(core, ctx, &json!({ "source": "slides" })),
        None => video(core, ctx, &json!({})),
    }
}

/// The icon menu's entry while recording: (id, "Stop recording").
pub fn menu_items(core: &Core) -> Vec<(String, String, &'static str)> {
    if !running(core) {
        return Vec::new();
    }
    let lang = core.lang();
    // The clean desktop, switched from the icon's menu too (VID-018, VID-020).
    let clean = if core.settings.get_bool("video.hideDesktopIcons") {
        tr(lang, "tray.show_desktop_icons", &[])
    } else {
        tr(lang, "tray.hide_desktop_icons", &[])
    };
    // Pause and resume from the icon's menu too (VID-012, VID-020).
    let paused = service(core)
        .current
        .lock()
        .unwrap()
        .as_ref()
        .is_some_and(|r| r.recorder.state() == State::Paused);
    let pause = if paused {
        tr(lang, "tray.resume_recording", &[])
    } else {
        tr(lang, "tray.pause_recording", &[])
    };
    let mut items = vec![
        // "Recording · 0:03:12": the shell brings the bar forward when it is chosen.
        (
            "recording-status".into(),
            status_text(core).unwrap_or_default(),
            "record.status",
        ),
        ("recording-pause".into(), pause, "record.toggle"),
        (
            "recording".into(),
            tr(lang, "tray.stop_recording", &[]),
            "record.stop",
        ),
        // Restart and Cancel: the bar asks first after 10 s, as from the bar (VID-014).
        (
            "recording-restart".into(),
            tr(lang, "tray.restart_recording", &[]),
            "record.restart",
        ),
        (
            "recording-cancel".into(),
            tr(lang, "tray.cancel_recording", &[]),
            "record.cancel",
        ),
        ("clean-desktop".into(), clean, "record.clean_desktop"),
    ];
    // Live drawing (VID-048), when the Video tab allows it (VID-051).
    if core.settings.get_bool("video.liveDraw") {
        let label = if crate::livedraw::is_on(core) {
            "tray.live_draw_off"
        } else {
            "tray.live_draw"
        };
        items.push(("recording-draw".into(), tr(lang, label, &[]), "record.draw"));
    }
    items
}

/// The recording's state line for the icon's menu: "Recording · 0:03:12" or "Paused ·
/// 0:03:12" (VID-020); none without a recording.
pub fn status_text(core: &Core) -> Option<String> {
    let rec = service(core);
    let current = rec.current.lock().unwrap();
    let r = current.as_ref()?;
    let time = clock_text(r.recorder.recorded().as_secs_f64());
    let key = if r.recorder.state() == State::Paused {
        "tray.paused_status"
    } else {
        "tray.recording_status"
    };
    Some(tr(core.lang(), key, &[("time", &time)]))
}

/// `record.clean_desktop` (VID-018): the desktop's icons hidden or shown, now if a
/// recording is ready or under way, and for the next ones; without `on`, switches.
pub fn clean_desktop(core: &Core, ctx: &Context, p: &Value) -> CommandResult {
    let now = core.settings.get_bool("video.hideDesktopIcons");
    let on = p.get("on").and_then(Value::as_bool).unwrap_or(!now);
    store(core, ctx, "video.hideDesktopIcons", json!(on))?;
    let active = service(core).ready.lock().unwrap().is_some() || running(core);
    if active {
        if on {
            hide_icons(core);
        } else {
            restore_icons(core);
        }
    }
    let state = status(core);
    if state["status"] != "idle" {
        bar(core, Some(state.clone()));
    }
    Ok(json!({ "cleanDesktop": on, "status": state["status"] }))
}

/// The monitor of the recording, or of the area waiting to be recorded: live drawing
/// covers it (VID-048).
pub(crate) fn drawing_monitor(core: &Core) -> Option<(Rect, f64)> {
    let svc = service(core);
    // Narrated slides (VID-073): the monitor where the editor shows them.
    if let Some(r) = crate::slides_mode::frame_rect(core) {
        return monitor_of(r).or_else(|| most_of(r));
    }
    let current = svc.current.lock().unwrap().as_ref().map(|r| r.rect);
    let rect = current.or_else(|| svc.ready.lock().unwrap().as_ref().map(|r| r.rect))?;
    monitor_of(rect)
}

/// The monitor under the pointer: its place and scale.
pub(crate) fn pointer_monitor() -> Option<(Rect, f64)> {
    let (x, y) = platform::cursor_position().unwrap_or((0, 0));
    monitors()
        .ok()?
        .into_iter()
        .map(|(_, i)| i)
        .find(|i| i.rect.contains(x, y))
        .map(|i| (i.rect, i.scale as f64))
}

/// The monitor showing most of `r` (its middle may be off every monitor).
fn most_of(r: Rect) -> Option<(Rect, f64)> {
    monitors()
        .ok()?
        .into_iter()
        .map(|(_, i)| i)
        .filter_map(|i| {
            let seen = i.rect.intersect(&r)?;
            Some((seen.width as u64 * seen.height as u64, i))
        })
        .max_by_key(|(area, _)| *area)
        .map(|(_, i)| (i.rect, i.scale as f64))
}

/// The monitor holding the middle of `r`: its place and scale.
fn monitor_of(r: Rect) -> Option<(Rect, f64)> {
    let (cx, cy) = (r.x + r.width as i32 / 2, r.y + r.height as i32 / 2);
    monitors()
        .ok()?
        .into_iter()
        .map(|(_, i)| i)
        .find(|i| i.rect.contains(cx, cy))
        .map(|i| (i.rect, i.scale as f64))
}

/// The area `p` asks for (VID-024): `source` `screen` (a `monitor`: `primary`,
/// `pointer` or its number) or `region` (`x`, `y`, `width`, `height`, physical).
fn area(p: &Value, lang: Lang) -> Result<(Rect, f64, Value), CommandError> {
    let bad = |what: &str| CommandError::new(ErrorCode::InvalidParams, what.to_string());
    let list = monitors().map_err(|e| crate::failed(lang, e))?;
    match p.get("source").and_then(Value::as_str).unwrap_or("screen") {
        "screen" => {
            let which = p.get("monitor").cloned().unwrap_or(json!("primary"));
            let found = match &which {
                Value::Number(n) => list
                    .iter()
                    .find(|(_, i)| i.id as u64 == n.as_u64().unwrap_or(u64::MAX)),
                Value::String(s) if s == "pointer" => {
                    let (x, y) = platform::cursor_position().unwrap_or((0, 0));
                    list.iter().find(|(_, i)| i.rect.contains(x, y))
                }
                Value::String(s) if s == "primary" => list.iter().find(|(_, i)| i.primary),
                // By its name (the Video tab's Monitor, VID-004); one that is gone: the
                // one under the pointer.
                Value::String(s) if !s.is_empty() => list.iter().find(|(_, i)| i.name == *s).or_else(|| {
                    let (x, y) = platform::cursor_position().unwrap_or((0, 0));
                    list.iter().find(|(_, i)| i.rect.contains(x, y))
                }),
                _ => return Err(bad("monitor: primary, pointer, a monitor's number or its name")),
            }
            .or_else(|| list.first())
            .map(|(_, i)| i.clone())
            .ok_or_else(|| crate::failed(lang, "no monitor"))?;
            Ok((
                found.rect,
                found.scale as f64,
                json!({ "type": "screen", "monitor": found.id, "name": found.name }),
            ))
        }
        "region" => {
            let n = |k: &str| p.get(k).and_then(Value::as_f64);
            let (Some(x), Some(y), Some(w), Some(h)) = (n("x"), n("y"), n("width"), n("height")) else {
                return Err(bad("region: x, y, width and height"));
            };
            let r = Rect {
                x: x as i32,
                y: y as i32,
                width: w.max(0.0) as u32,
                height: h.max(0.0) as u32,
            };
            if r.width < xs_video::MIN_AREA || r.height < xs_video::MIN_AREA {
                return Err(CommandError::new(
                    ErrorCode::InvalidParams,
                    tr(lang, "errors.record_too_small", &[]),
                ));
            }
            let (monitor, scale) = monitor_of(r).ok_or_else(|| bad("region: outside every monitor"))?;
            // A recording stays on one monitor (VID-003).
            let r = r
                .intersect(&monitor)
                .ok_or_else(|| bad("region: outside every monitor"))?;
            Ok((r, scale, json!({ "type": "region", "rect": r })))
        }
        _ => Err(bad("source: screen or region")),
    }
}

/// A window's area (VID-005): its place now, its monitor's scale, and the source.
fn window_area(id: u32, lang: Lang) -> Result<(Rect, f64, Value), CommandError> {
    let w = xcap::Window::all()
        .ok()
        .and_then(|l| l.into_iter().find(|w| w.id().ok() == Some(id)))
        .ok_or_else(|| {
            CommandError::new(
                ErrorCode::NotFound,
                tr(lang, "errors.window_not_found", &[("title", &id.to_string())]),
            )
        })?;
    let rect = Rect {
        x: w.x().unwrap_or(0),
        y: w.y().unwrap_or(0),
        width: w.width().unwrap_or(0),
        height: w.height().unwrap_or(0),
    };
    let (monitor, scale) = monitor_of(rect).ok_or_else(|| crate::failed(lang, "no monitor"))?;
    let rect = rect.intersect(&monitor).unwrap_or(rect);
    let title = w.title().unwrap_or_default();
    Ok((
        rect,
        scale,
        json!({ "type": "window", "id": id, "title": title, "rect": rect }),
    ))
}

/// Where the video goes: the path asked for, or the library's month folder.
fn file_path(core: &Core, p: &Value, lang: Lang) -> PathBuf {
    if let Some(path) = p.get("path").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        return PathBuf::from(path);
    }
    let now = chrono::Local::now();
    let folder = xs_library::library(core)
        .root()
        .join(now.format("%Y-%m").to_string());
    let _ = std::fs::create_dir_all(&folder);
    let base = format!(
        "{} {}",
        tr(lang, "record.file_name", &[]),
        now.format("%Y-%m-%d %H.%M.%S")
    );
    let first = folder.join(format!("{base}.mp4"));
    if !first.exists() {
        return first;
    }
    (2..)
        .map(|n| folder.join(format!("{base} ({n}).mp4")))
        .find(|p| !p.exists())
        .unwrap_or(first)
}

fn status_of(r: &Running) -> Value {
    json!({
        "status": match r.recorder.state() {
            State::Recording => "recording",
            State::Paused => "paused",
            State::Finalizing => "finalizing",
            State::Done => "finalizing",
        },
        "elapsed": (r.recorder.recorded().as_secs_f64() * 10.0).round() / 10.0,
        "source": r.source,
        "area": r.rect,
        "path": r.path,
        "width": r.recorder.width,
        "height": r.recorder.height,
        "fps": r.recorder.fps,
        "cursor": r.recorder.cursor(),
        "clicks": r.recorder.effects().clicks.is_some(),
        // The sound (VID-011): what is on now; its meters come from record.level.
        "microphone": r.recorder.microphone().is_some(),
        "systemAudio": r.recorder.system_audio(),
        "audio": r.recorder.audio,
        // The timer (VID-015), in seconds of recording.
        "limit": r.recorder.limit().map(|l| l.as_secs_f64()),
    })
}

/// [`status_of`] with what depends on the core: the pill (VID-016).
fn status_with(core: &Core, r: &Running) -> Value {
    let mut v = status_of(r);
    v["compact"] = json!(compact(core, r.rect));
    v
}

/// The border and the bar follow a recorded window that moves (VID-005, VID-016):
/// where it is, asked a few times a second while its recording lasts.
#[cfg(windows)]
fn follow_window(core: &Arc<Core>, id: u32) {
    let weak = Arc::downgrade(core);
    let started = std::thread::Builder::new()
        .name("rec-follow".into())
        .spawn(move || {
            // The monitor it started on: the border stays inside it, as the area did.
            let mut screen: Option<Rect> = None;
            loop {
                std::thread::sleep(Duration::from_millis(300));
                let Some(core) = weak.upgrade() else { return };
                // Minimized, it is far off screen: the border stays where it was.
                let Some(b) = crate::steps_win::window_rect(id as isize).filter(|b| b[0] > -10_000.0) else {
                    continue;
                };
                let rect = Rect {
                    x: b[0].round() as i32,
                    y: b[1].round() as i32,
                    width: b[2].round().max(1.0) as u32,
                    height: b[3].round().max(1.0) as u32,
                };
                let state = {
                    let rec = service(&core);
                    let mut current = rec.current.lock().unwrap();
                    let Some(r) = current.as_mut() else { return };
                    if r.source["id"].as_u64() != Some(id as u64) {
                        return;
                    }
                    let start = r.rect;
                    let mon = *screen.get_or_insert_with(|| monitor_of(start).map_or(start, |m| m.0));
                    // Wholly off its monitor, the border stays where it was.
                    let Some(rect) = rect.intersect(&mon) else {
                        continue;
                    };
                    if r.rect == rect {
                        continue;
                    }
                    r.rect = rect;
                    status_with(&core, r)
                };
                bar(&core, Some(state));
            }
        });
    if let Err(e) = started {
        tracing::warn!(error = %e, "the recorded window is not followed");
    }
}

/// The shortest and the longest timer (VID-015).
const TIMER_RANGE: std::ops::RangeInclusive<f64> = 5.0..=12.0 * 3600.0;

/// `record.timer` (VID-015): the time it stops by itself, in seconds of recording
/// (pauses do not count), or none; while Ready or recording. During the recording it
/// must be more than what is recorded already.
pub fn timer(core: &Core, ctx: &Context, p: &Value) -> CommandResult {
    let lang = ctx.lang;
    let seconds = p.get("seconds").and_then(Value::as_f64).filter(|s| *s > 0.0);
    if let Some(s) = seconds {
        if !TIMER_RANGE.contains(&s) {
            return Err(CommandError::new(
                ErrorCode::InvalidParams,
                tr(lang, "errors.timer_range", &[]),
            ));
        }
    }
    let limit = seconds.map(Duration::from_secs_f64);
    let svc = service(core);
    let current = svc.current.lock().unwrap();
    if let Some(r) = current.as_ref() {
        let recorded = r.recorder.recorded().as_secs_f64();
        if seconds.is_some_and(|s| s <= recorded) {
            return Err(CommandError::new(
                ErrorCode::InvalidParams,
                tr(
                    lang,
                    "errors.timer_too_short",
                    &[("recorded", &clock_text(recorded))],
                ),
            ));
        }
        r.recorder.set_limit(limit);
        let state = status_with(core, r);
        drop(current);
        bar(core, Some(state.clone()));
        return Ok(state);
    }
    drop(current);
    let mut ready = svc.ready.lock().unwrap();
    let r = ready.as_mut().ok_or_else(|| not_recording(lang))?;
    r.limit = limit;
    let r = r.clone();
    drop(ready);
    let state = ready_state(core, &r);
    bar(core, Some(state.clone()));
    Ok(state)
}

/// `h:mm:ss`, or `m:ss` under an hour.
fn clock_text(seconds: f64) -> String {
    let s = seconds.floor() as u64;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

/// `record.cursor` (VID-044): shows or hides the pointer from now on; without `on`,
/// switches it. It also becomes the setting for the next recordings.
pub fn cursor(core: &Core, ctx: &Context, p: &Value) -> CommandResult {
    let svc = service(core);
    let current = svc.current.lock().unwrap();
    let now = current
        .as_ref()
        .map(|r| r.recorder.cursor())
        .unwrap_or_else(|| core.settings.get_bool("video.cursor"));
    let on = p.get("on").and_then(Value::as_bool).unwrap_or(!now);
    if let Some(r) = current.as_ref() {
        r.recorder.set_cursor(on);
    }
    drop(current);
    let _ = store(core, ctx, "video.cursor", json!(on));
    let state = status(core);
    if state["status"] != "idle" {
        bar(core, Some(state.clone()));
    }
    Ok(json!({ "cursor": on, "status": state["status"] }))
}

fn tell(core: &Core, source: Source, event: &str, data: Value) {
    core.events.publish(event, source, data.clone());
    core.host().recording_event(data);
}

/// `record.start`.
pub fn start(core: &Arc<Core>, ctx: &Context, p: &Value) -> CommandResult {
    let lang = ctx.lang;
    let svc = service(core);
    let busy = || CommandError::new(ErrorCode::Busy, tr(lang, "errors.record_busy", &[]));
    // Video and steps never record at once (APP-028, SMT-022).
    if running(core) || crate::steps_rec::running(core) {
        return Err(busy());
    }
    // Without an area in `p`, the one chosen on screen (Ready).
    let asks_area = p.get("source").is_some()
        || p.get("x").is_some()
        || p.get("monitor").is_some()
        || p.get("window").is_some();
    let ready = if asks_area {
        None
    } else {
        svc.ready.lock().unwrap().take()
    };
    // The meters of Ready let go of the devices: the recording takes them.
    svc.meter.lock().unwrap().take();
    // The countdown (VID-008): from the bar, the setting's; from automation only when
    // asked (VID-024). Esc goes back to Ready.
    let countdown = p.get("countdown").and_then(Value::as_f64).unwrap_or_else(|| {
        if ready.is_some() && !ctx.source.is_automation() {
            core.settings
                .get("video.countdown")
                .and_then(|v| v.as_str().and_then(|s| s.parse::<f64>().ok()))
                .unwrap_or(0.0)
        } else {
            0.0
        }
    });
    if countdown > 0.0 {
        if let Some(r) = &ready {
            let mut shown = ready_state(core, r);
            shown["status"] = json!("countdown");
            bar(core, Some(shown));
        }
        use std::sync::atomic::Ordering;
        svc.counting.store(true, Ordering::Relaxed);
        // Large, in the middle of the area; of its monitor when the area is small
        // (VID-008).
        let done = match ready.as_ref().map(|r| r.rect) {
            Some(rect) => {
                let middle = if rect.width < 320 || rect.height < 240 {
                    monitor_of(rect).map_or(rect, |(m, _)| m)
                } else {
                    rect
                };
                core.host().countdown_at(
                    countdown,
                    (
                        middle.x + middle.width as i32 / 2,
                        middle.y + middle.height as i32 / 2,
                    ),
                )
            }
            None => core.host().countdown(countdown),
        };
        svc.counting.store(false, Ordering::Relaxed);
        if !done {
            if let Some(r) = ready {
                bar(core, Some(ready_state(core, &r)));
                *svc.ready.lock().unwrap() = Some(r);
            }
            return Err(crate::cancelled(lang));
        }
    }
    // VID-030: the start's delay counts from here, Record pressed or the countdown
    // over.
    let pressed = std::time::Instant::now();
    let ready_limit = ready.as_ref().and_then(|r| r.limit);
    let open = match &ready {
        Some(r) => r.open,
        None => opens_editor(core, ctx.source, p),
    };
    let again_of = ready.clone();
    let asked_window = p.get("window").and_then(Value::as_u64).map(|w| w as u32);
    let window = ready.as_ref().and_then(|r| r.window).or(asked_window);
    // Narrated slides (VID-071): their pictures at the video's size, not the screen.
    let slides = (p.get("source").and_then(Value::as_str) == Some("slides"))
        .then(|| {
            crate::slides_mode::feed(core)
                .zip(crate::slides_mode::size(core))
                .ok_or_else(|| CommandError::new(ErrorCode::NotFound, tr(lang, "errors.slides_off", &[])))
        })
        .transpose()?;
    let (rect, scale, source) = match (ready, asked_window, &slides) {
        (_, _, Some((_, (w, h)))) => (
            Rect {
                x: 0,
                y: 0,
                width: *w,
                height: *h,
            },
            1.0,
            json!({ "type": "slides" }),
        ),
        (Some(r), _, None) => (r.rect, r.scale, r.source),
        (None, Some(id), None) => window_area(id, lang)?,
        (None, None, None) => area(p, lang)?,
    };
    // Not held while the engine starts: the icon's menu asks whether one runs.
    if running(core) {
        return Err(busy());
    }
    let setting = |key: &str| {
        core.settings
            .get(key)
            .and_then(|v| v.as_str().map(str::to_string))
    };
    let quality = p
        .get("quality")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| setting("video.quality"))
        .and_then(|q| Quality::parse(&q))
        .unwrap_or(Quality::High);
    let max_size = p
        .get("maxSize")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| setting("video.maxSize"))
        .and_then(|m| MaxSize::parse(&m))
        .unwrap_or(MaxSize::ReduceHighDensity);
    // Slides are made at the size chosen, whatever the screen (VID-074).
    let max_size = if slides.is_some() {
        MaxSize::Original
    } else {
        max_size
    };
    let limit = p
        .get("limit")
        .and_then(Value::as_f64)
        .filter(|s| *s > 0.0)
        .map(Duration::from_secs_f64)
        .or(ready_limit);
    let path = file_path(core, p, lang);
    // VID-022: written into the recovery folder while it records, with what Recover
    // work needs if the app dies.
    let rid = xs_editor::recovery::new_id();
    svc.live.lock().unwrap().push(rid.clone());
    let rdir = recovery_dir(core);
    let _ = std::fs::create_dir_all(&rdir);
    let recovery_file = rdir.join(format!("{rid}.mp4"));
    let meta = json!({
        "path": path,
        "open": open,
        "started": chrono::Utc::now().to_rfc3339(),
    });
    let _ = xs_core::paths::write_atomic(
        &rdir.join(format!("{rid}.json")),
        &serde_json::to_vec_pretty(&meta).unwrap_or_default(),
    );
    // The panel and the editor stay out of the video, still on screen (VID-017),
    // from its first picture.
    // Not with slides: the editor is where they show.
    let hide = slides.is_none() && core.settings.get_bool("capture.hideOnCapture");
    if hide {
        core.host().hide_for_capture(true);
    }
    let recorder = Recorder::start(xs_video::Options {
        area: Area {
            x: rect.x,
            y: rect.y,
            width: rect.width,
            height: rect.height,
        },
        scale,
        quality,
        max_size,
        limit,
        software_only: core.settings.get_bool("video.softwareEncoding"),
        // Over slides too, while it is on them (VID-072).
        cursor: p
            .get("cursor")
            .and_then(Value::as_bool)
            .unwrap_or_else(|| core.settings.get_bool("video.cursor")),
        system_audio: p
            .get("systemAudio")
            .and_then(Value::as_bool)
            .unwrap_or_else(|| core.settings.get_bool("video.systemAudio")),
        window: window.map(|w| w as isize),
        effects: effects_for(core, slides.is_some()),
        path: path.clone(),
        recovery: Some(recovery_file.clone()),
        microphone: microphone_of(core, p),
        slides: slides.map(|(feed, _)| xs_video::slides::Source(feed)),
        // Each in its own track, named in the app's language (VID-042).
        sound_tracks: (!core.settings.get_bool("video.combineAudioTracks")).then(|| track_names(lang)),
    })
    .map_err(|e| {
        if hide {
            core.host().hide_for_capture(false);
        }
        forget_recovery(core, &rid);
        ended(core, &rid);
        // From the bar: it stays Ready, to try again or cancel.
        if let Some(r) = &again_of {
            *svc.ready.lock().unwrap() = Some(r.clone());
            warm(core, r);
        }
        CommandError::new(
            ErrorCode::Internal,
            tr(lang, "errors.record_failed", &[("reason", &e)]),
        )
    })?;
    let again = again_of.unwrap_or(Ready {
        rect,
        scale,
        source: source.clone(),
        limit,
        window,
        open,
    });
    let running = Running {
        recorder,
        source,
        path,
        rect,
        open,
        again,
        pressed,
        rid,
        started_at: chrono::Local::now(),
        apps: crate::rec_apps::AppWatch::start(),
    };
    let status = status_with(core, &running);
    {
        let mut current = svc.current.lock().unwrap();
        if current.is_some() {
            // Another one started meanwhile: this one goes.
            drop(current);
            let rid = running.rid.clone();
            let _ = running.recorder.cancel();
            forget_recovery(core, &rid);
            ended(core, &rid);
            return Err(busy());
        }
        *current = Some(running);
    }
    bar(core, Some(status.clone()));
    // A window recorded: its border and bar follow it when it moves (VID-005, VID-016).
    #[cfg(windows)]
    if let Some(id) = window {
        follow_window(core, id);
    }
    tracing::info!(
        width = status["width"].as_u64(),
        height = status["height"].as_u64(),
        fps = status["fps"].as_u64(),
        "recording started"
    );
    // Automation never records without the user seeing it (APP-032).
    if ctx.source.is_automation() {
        core.host().notify(
            "automation",
            &tr(lang, "notify.recording_title", &[]),
            &tr(lang, "notify.recording_automation", &[]),
        );
    }
    tell(core, ctx.source, "record.started", status.clone());
    watch(Arc::downgrade(core), ctx.source);
    Ok(status)
}

/// Finishes the recording when it ends by itself (its time limit, or a failure).
fn watch(core: Weak<Core>, source: Source) {
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_millis(250));
        let Some(core) = core.upgrade() else { return };
        let svc = service(&core);
        let mut current = svc.current.lock().unwrap();
        match current.as_ref() {
            None => return,
            Some(r) if r.recorder.finished() => {
                let r = current.take().expect("checked");
                drop(current);
                let _ = finish(&core, source, r, false, core.lang());
                return;
            }
            Some(_) => {}
        }
    });
}

/// Stops (or cancels) `r` and reports the file.
fn finish(core: &Core, source: Source, r: Running, cancel: bool, lang: Lang) -> CommandResult {
    crate::livedraw::recording_ended(core);
    restore_icons(core);
    // The sound as it was at the end (VID-011: it can be switched while recording).
    let wants_audio = r.recorder.system_audio();
    let wants_mic = r.recorder.microphone().is_some();
    let open = r.open;
    let pressed = r.pressed;
    let rid = r.rid.clone();
    let was_slides = r.source["type"] == "slides";
    // What it was (VID-054): the source, when and the apps in front.
    let source_kind = r.source["type"].as_str().unwrap_or("region").to_string();
    let started_at = r.started_at;
    let (first_app, apps) = r.apps.finish();
    let summary = if cancel {
        r.recorder.cancel()
    } else {
        r.recorder.stop()
    };
    bar(core, None);
    // Narrated slides saved: the mode closes and the video shows (VID-071);
    // cancelled, the slides stay to try again.
    if was_slides && !cancel {
        crate::slides_mode::close(core);
    }
    if core.settings.get_bool("capture.hideOnCapture") {
        core.host().hide_for_capture(false);
    }
    // VID-022: a recording that ended (or was cancelled) leaves nothing to recover;
    // one that failed stays for Recover work if its file is there.
    if summary.is_ok() || !recovery_dir(core).join(format!("{rid}.mp4")).exists() {
        forget_recovery(core, &rid);
    }
    ended(core, &rid);
    let result = match summary {
        Ok(s) if s.cancelled => {
            tell(core, source, "record.cancelled", json!({ "status": "cancelled" }));
            return Ok(json!({ "status": "cancelled" }));
        }
        // Under 1 s: no video, and a notice (VID-013).
        Ok(s) if !cancel && s.duration < MIN_SECONDS => {
            let _ = std::fs::remove_file(&s.path);
            core.host().notify(
                "captures",
                &tr(lang, "notify.recording_too_short_title", &[]),
                &tr(lang, "notify.recording_too_short_body", &[]),
            );
            let value = json!({ "status": "too_short", "duration": (s.duration * 100.0).round() / 100.0 });
            tell(core, source, "record.stopped", value.clone());
            return Ok(value);
        }
        Ok(s) => s,
        Err(e) => {
            tell(
                core,
                source,
                "record.failed",
                json!({ "status": "failed", "reason": e }),
            );
            return Err(CommandError::new(
                ErrorCode::Internal,
                tr(lang, "errors.record_failed", &[("reason", &e)]),
            ));
        }
    };
    // Its capture details beside it (VID-054): what the library shows and filters by.
    // Never the windows' titles nor anything said or shown.
    let capture = json!({
        "capturedAt": started_at.to_rfc3339(),
        "duration": (result.duration * 100.0).round() / 100.0,
        "width": result.width,
        "height": result.height,
        "fps": result.fps,
        "codec": "H.264",
        "encoder": result.encoder,
        "source": source_kind,
        "devices": {
            "microphone": result.microphone,
            "systemAudio": result.system_audio,
        },
        "app": first_app,
        "apps": apps,
        "url": null,
    });
    if let Err(e) = xs_library::xmeta::set_capture(&result.path, capture) {
        tracing::warn!(error = %e, "the video's capture details were not kept");
    }
    // The library picks the file up (VID-054), with those details.
    let library = xs_library::library(core);
    library.scan();
    library.reread(&result.path);
    let value = json!({
        "status": "done",
        "path": result.path,
        "duration": (result.duration * 100.0).round() / 100.0,
        "width": result.width,
        "height": result.height,
        "fps": result.fps,
        "frames": result.frames,
        "bytes": result.bytes,
        "encoder": result.encoder,
        "audio": result.audio,
        "microphone": result.microphone,
    });
    // VID-030: from Record to the first frame, and the frames lost.
    let startup_ms = result
        .first_frame_at
        .map(|t| t.saturating_duration_since(pressed).as_millis() as u64);
    let mut value = value;
    if let Some(ms) = startup_ms {
        value["startupMs"] = json!(ms);
    }
    value["lateFrames"] = json!(result.late_frames);
    let mut warnings = Vec::new();
    if result.window_closed {
        // The window it followed closed (VID-005).
        warnings.push(tr(lang, "notify.recording_window_closed", &[]));
    }
    if result.low_disk {
        // It stopped by itself: less than 1 GB was left (VID-023).
        warnings.push(tr(lang, "notify.recording_low_disk", &[]));
    }
    if result.time_up {
        // The timer ran out (VID-015).
        warnings.push(tr(lang, "notify.recording_time_up", &[]));
    }
    if result.monitor_gone {
        // The monitor recorded was unplugged (VID-004).
        warnings.push(tr(lang, "notify.recording_monitor_gone", &[]));
    }
    if wants_audio && !result.system_audio {
        // Asked for and missing: no sound output was on (VID-040, VID-043).
        warnings.push(tr(lang, "notify.recording_no_audio", &[]));
    }
    if wants_mic && !result.microphone {
        // Asked for and never there: no microphone was plugged in (VID-043).
        warnings.push(tr(lang, "notify.recording_no_mic", &[]));
    }
    // The screen came out black (VID-029): protected content, or a graphics driver
    // the capture does not get along with. Slides are drawn here: never.
    if source_kind != "slides" && xs_video::all_black(&result.path, result.duration) {
        warnings.push(tr(lang, "notify.recording_black", &[]));
        value["black"] = json!(true);
    }
    if !warnings.is_empty() {
        value["warnings"] = json!(warnings);
    }
    tracing::info!(
        frames = result.frames,
        late_frames = result.late_frames,
        startup_ms = startup_ms,
        bytes = result.bytes,
        encoder = result.encoder,
        "recording saved"
    );
    // Open in (VID-052): the editor shows it on its first frame, ready to play; with
    // None it stays in the library and the tray, and the notice opens it.
    let opened = open
        && core
            .call(
                Source::Ui,
                "document.open",
                json!({ "path": result.path, "show": true }),
                Some(lang),
            )
            .map_err(|e| tracing::warn!(error = %e.message, "the video did not open"))
            .is_ok();
    value["opened"] = json!(opened);
    let mut body = tr(
        lang,
        "notify.recording_saved_body",
        &[("seconds", &format!("{:.0}", result.duration.round()))],
    );
    if let Some(w) = value["warnings"][0].as_str() {
        body = format!("{body} {w}");
    }
    if !opened || value.get("warnings").is_some() {
        core.host().notify_opening(
            "captures",
            &tr(lang, "notify.recording_saved_title", &[]),
            &body,
            json!({ "path": result.path, "folder": true }),
        );
    }
    core.events
        .publish("file.written", source, json!({ "path": result.path }));
    tell(core, source, "record.stopped", value.clone());
    Ok(value)
}

fn take(core: &Core, lang: Lang) -> Result<Running, CommandError> {
    service(core)
        .current
        .lock()
        .unwrap()
        .take()
        .ok_or_else(|| not_recording(lang))
}

/// Less than this recorded makes no video (VID-013).
const MIN_SECONDS: f64 = 1.0;

/// Quitting during a recording (APP-004, VID-013): the quit dialog names it, and its
/// yes (Stop and save) leaves the video in the library; the session ending does the
/// same. Ready, with nothing recorded yet, just ends.
pub(crate) struct RecordQuitGuard(pub(crate) std::sync::Weak<Core>);

impl xs_core::core::QuitGuard for RecordQuitGuard {
    fn pending(&self, lang: Lang) -> Vec<Value> {
        let Some(core) = self.0.upgrade() else {
            return Vec::new();
        };
        let rec = service(&core);
        let current = rec.current.lock().unwrap();
        current
            .iter()
            .map(|r| {
                let time = clock_text(r.recorder.recorded().as_secs_f64());
                json!({
                    "kind": "recording",
                    "name": tr(lang, "ui.editor.recording_quit_name", &[("time", &time)]),
                })
            })
            .collect()
    }

    fn before_quit(&self) {
        let Some(core) = self.0.upgrade() else { return };
        if service(&core).ready.lock().unwrap().take().is_some() {
            service(&core).meter.lock().unwrap().take();
            restore_icons(&core);
            bar(&core, None);
        }
        let running = service(&core).current.lock().unwrap().take();
        if let Some(mut r) = running {
            // Into the library; no editor opens while quitting.
            r.open = false;
            let lang = core.lang();
            if let Err(e) = finish(&core, Source::Ui, r, false, lang) {
                tracing::warn!(error = %e.message, "the recording could not be saved on quitting");
            }
        }
    }
}

/// `record.stop`: waits for the file.
pub fn stop(core: &Core, ctx: &Context) -> CommandResult {
    let r = take(core, ctx.lang)?;
    finish(core, ctx.source, r, false, ctx.lang)
}

/// `record.cancel`: ends without a file (VID-014); when Ready, nothing is recorded.
pub fn cancel(core: &Core, ctx: &Context) -> CommandResult {
    if service(core).ready.lock().unwrap().take().is_some() {
        service(core).meter.lock().unwrap().take();
        crate::livedraw::recording_ended(core);
        restore_icons(core);
        bar(core, None);
        tell(
            core,
            ctx.source,
            "record.cancelled",
            json!({ "status": "cancelled" }),
        );
        return Ok(json!({ "status": "cancelled" }));
    }
    let r = take(core, ctx.lang)?;
    finish(core, ctx.source, r, true, ctx.lang)
}

/// `record.restart` (VID-014): drops what was recorded and goes back to Ready, same
/// area and settings; Record counts down again.
pub fn restart(core: &Core, ctx: &Context) -> CommandResult {
    let r = take(core, ctx.lang)?;
    // Narrated slides (VID-072): dropped as with Cancel; the mode waits to record again.
    if r.source["type"] == "slides" {
        finish(core, ctx.source, r, true, ctx.lang)?;
        return Ok(json!({ "status": "ready", "source": { "type": "slides" } }));
    }
    let again = r.again.clone();
    let rid = r.rid.clone();
    let _ = r.recorder.cancel();
    forget_recovery(core, &rid);
    ended(core, &rid);
    if core.settings.get_bool("capture.hideOnCapture") {
        core.host().hide_for_capture(false);
    }
    *service(core).ready.lock().unwrap() = Some(again.clone());
    warm(core, &again);
    let state = ready_state(core, &again);
    bar(core, Some(state.clone()));
    tell(core, ctx.source, "record.ready", state.clone());
    Ok(state)
}

/// `record.image` (VID-010): an image of the area instead of a video. When Ready it
/// closes the recording; while recording it drops what was recorded first. The image
/// goes the normal way of a capture (CAP-054).
pub fn image(core: &Core, ctx: &Context) -> CommandResult {
    let svc = service(core);
    let ready = svc.ready.lock().unwrap().take();
    let rect = match ready {
        Some(r) => r.rect,
        None => {
            let r = take(core, ctx.lang)?;
            let rect = r.rect;
            let rid = r.rid.clone();
            let _ = r.recorder.cancel();
            forget_recovery(core, &rid);
            ended(core, &rid);
            if core.settings.get_bool("capture.hideOnCapture") {
                core.host().hide_for_capture(false);
            }
            rect
        }
    };
    crate::livedraw::recording_ended(core);
    restore_icons(core);
    bar(core, None);
    tell(
        core,
        ctx.source,
        "record.cancelled",
        json!({ "status": "cancelled" }),
    );
    core.call(
        ctx.source,
        "capture.region",
        json!({ "rect": rect, "open": "editor" }),
        Some(ctx.lang),
    )
}

/// `record.pause` and `record.resume` (VID-012).
pub fn pause(core: &Core, ctx: &Context, pause: bool) -> CommandResult {
    let svc = service(core);
    let current = svc.current.lock().unwrap();
    let r = current.as_ref().ok_or_else(|| not_recording(ctx.lang))?;
    if pause {
        r.recorder.pause();
    } else {
        r.recorder.resume();
    }
    let status = status_with(core, r);
    drop(current);
    bar(core, Some(status.clone()));
    tell(
        core,
        ctx.source,
        if pause { "record.paused" } else { "record.resumed" },
        status.clone(),
    );
    Ok(status)
}

/// `record.status`.
pub fn status(core: &Core) -> Value {
    let svc = service(core);
    if let Some(r) = svc.current.lock().unwrap().as_ref() {
        return status_with(core, r);
    }
    if svc.counting.load(std::sync::atomic::Ordering::Relaxed) {
        return json!({ "status": "countdown" });
    }
    let ready = svc.ready.lock().unwrap().clone();
    match ready {
        Some(r) => ready_state(core, &r),
        None => json!({ "status": "idle" }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    /// VID-002, CAP-009: an area already chosen (the universal capture's Video) is
    /// Ready at once with that size; one too small is refused.
    #[test]
    fn an_area_already_chosen_is_ready() {
        let core = Core::for_tests_with(xs_core::platform::Platform::Windows, vec![crate::extension()]);
        let call = |id: &str, p: Value| core.call(Source::Cli, id, p, Some(Lang::En));
        let small = call(
            "record.video",
            json!({"area": {"x": 0, "y": 0, "width": 10, "height": 10}}),
        );
        assert_eq!(small.unwrap_err().code, ErrorCode::InvalidParams);
        let r = call(
            "record.video",
            json!({"area": {"x": 0, "y": 0, "width": 800, "height": 600}}),
        )
        .unwrap();
        assert_eq!(r["status"], "ready");
        assert_eq!(
            (r["area"]["width"].clone(), r["area"]["height"].clone()),
            (json!(800), json!(600))
        );
        assert_eq!(call("record.cancel", json!({})).unwrap()["status"], "cancelled");
        // Repeat last capture repeats it, choosing the area again (CAP-007).
        let last = core.recall(crate::LAST_KEY).unwrap();
        assert_eq!(last["command"], "record.video");
        assert!(last["params"].get("area").is_none());
    }

    /// VID-013, APP-004: Ready has nothing to lose and just ends on quitting; stopped
    /// under 1 s, no video; quitting while recording names it and, forced, stops and
    /// saves it. Records a small corner of the screen, into a temporary folder.
    #[test]
    fn stops_short_and_on_quitting() {
        let dir = tempfile::tempdir().unwrap();
        let core = Core::for_tests_with(xs_core::platform::Platform::Windows, vec![crate::extension()]);
        let call = |id: &str, p: Value| core.call(Source::Cli, id, p, Some(Lang::En));
        call("settings.set", json!({"key": "video.camera", "value": false})).unwrap();
        call(
            "record.video",
            json!({"area": {"x": 0, "y": 0, "width": 320, "height": 240}}),
        )
        .unwrap();
        assert!(core.quit_pending(Lang::En).is_empty());
        call("app.quit", json!({"force": true})).unwrap();
        assert_eq!(call("record.status", json!({})).unwrap()["status"], "idle");

        let start = |path: &Path| {
            call(
                "record.start",
                json!({"source": "region", "x": 0, "y": 0, "width": 320, "height": 240,
                    "systemAudio": false, "microphone": false, "countdown": 0, "open": "none",
                    "path": path}),
            )
        };
        let short = dir.path().join("short.mp4");
        if let Err(e) = start(&short) {
            eprintln!("no recording on this computer: {}", e.message);
            return;
        }
        std::thread::sleep(Duration::from_millis(300));
        let r = call("record.stop", json!({})).unwrap();
        assert_eq!(r["status"], "too_short", "{r}");
        assert!(!short.exists());

        let kept = dir.path().join("kept.mp4");
        start(&kept).unwrap();
        std::thread::sleep(Duration::from_millis(1500));
        let pending = core.quit_pending(Lang::En);
        assert_eq!(pending.len(), 1, "{pending:?}");
        assert_eq!(pending[0]["kind"], "recording");
        call("app.quit", json!({"force": true})).unwrap();
        assert!(std::fs::metadata(&kept).is_ok_and(|m| m.len() > 0));
        // Its recording details beside it (VID-054).
        let capture = xs_library::xmeta::capture(&kept).expect("capture details");
        assert_eq!(capture["source"], "region", "{capture}");
        assert!(capture["duration"].as_f64().unwrap() >= 1.0, "{capture}");
        assert_eq!(capture["devices"]["microphone"], false);
        assert_eq!(call("record.status", json!({})).unwrap()["status"], "idle");
    }

    /// VID-003: while Ready, the area takes the width and height written, inside its
    /// monitor; under 64 × 64 it is refused; without Ready, it says so.
    #[test]
    fn the_ready_area_changes() {
        let core = Core::for_tests_with(xs_core::platform::Platform::Windows, vec![crate::extension()]);
        let call = |id: &str, p: Value| core.call(Source::Cli, id, p, Some(Lang::En));
        assert_eq!(
            call("record.area", json!({"width": 640})).unwrap_err().code,
            ErrorCode::NotRunning
        );
        let Some((m, _)) = monitor_of(Rect {
            x: 0,
            y: 0,
            width: 2,
            height: 2,
        }) else {
            eprintln!("no monitor at 0,0: skipped");
            return;
        };
        call(
            "record.video",
            json!({"area": {"x": m.x, "y": m.y, "width": 800, "height": 600}}),
        )
        .unwrap();
        let r = call("record.area", json!({"width": 1280, "height": 720})).unwrap();
        assert_eq!(
            (r["area"]["width"].as_u64(), r["area"]["height"].as_u64()),
            (Some(1280.min(m.width as u64)), Some(720.min(m.height as u64)))
        );
        // Larger than the monitor: as large as it, and inside it.
        let r = call("record.area", json!({"width": 100000, "x": m.x + 50})).unwrap();
        assert_eq!(r["area"]["width"].as_u64(), Some(m.width as u64));
        assert_eq!(r["area"]["x"].as_i64(), Some(m.x as i64));
        assert_eq!(
            call("record.area", json!({"width": 40})).unwrap_err().code,
            ErrorCode::InvalidParams
        );
        call("record.cancel", json!({})).unwrap();
    }

    /// VID-015: the timer needs a recording ready or under way, from 5 s to 12 h.
    #[test]
    fn the_timer_is_checked() {
        let core = Core::for_tests_with(xs_core::platform::Platform::Windows, vec![crate::extension()]);
        let call = |p: Value| core.call(Source::Cli, "record.timer", p, Some(Lang::En));
        assert_eq!(
            call(json!({"seconds": 2})).unwrap_err().code,
            ErrorCode::InvalidParams
        );
        assert_eq!(
            call(json!({"seconds": 50000})).unwrap_err().code,
            ErrorCode::InvalidParams
        );
        assert_eq!(
            call(json!({"seconds": 60})).unwrap_err().code,
            ErrorCode::NotFound
        );
        assert_eq!(clock_text(75.0), "1:15");
        assert_eq!(clock_text(3725.0), "1:02:05");
    }

    /// VID-018: the clean desktop is switched for the next recordings; with none
    /// ready or under way, the desktop is not touched.
    #[test]
    fn the_clean_desktop_switches() {
        let core = Core::for_tests_with(xs_core::platform::Platform::Windows, vec![crate::extension()]);
        let call = |p: Value| {
            core.call(Source::Cli, "record.clean_desktop", p, Some(Lang::En))
                .unwrap()
        };
        assert!(!core.settings.get_bool("video.hideDesktopIcons"));
        assert_eq!(call(json!({"on": true}))["cleanDesktop"], true);
        assert!(core.settings.get_bool("video.hideDesktopIcons"));
        assert!(core.recall(ICONS_KEY).is_none(), "no recording: the icons stay");
        assert_eq!(call(json!({}))["cleanDesktop"], false);
        assert!(!core.settings.get_bool("video.hideDesktopIcons"));
    }

    /// VID-022: a recording the app did not finish (here the sample video stands for
    /// its file) is in Recover work with its length and first frame; Recover makes
    /// it an MP4 where it would have been saved and opens it; Discard removes its
    /// files; one with nothing readable is not offered.
    #[test]
    fn a_video_cut_short_is_offered_and_recovered() {
        let dir = tempfile::tempdir().unwrap();
        let core = Core::for_tests_with(
            xs_core::platform::Platform::Windows,
            vec![crate::extension(), xs_editor::extension()],
        );
        let lib = dir.path().join("lib");
        core.remember("library.location", json!(lib));
        xs_editor::editor(&core).set_folders(lib.clone(), dir.path().join("rec"));
        let sample =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/video/three-colors.mp4");
        let rdir = recovery_dir(&core);
        std::fs::create_dir_all(&rdir).unwrap();
        // Left now: Recover work forgets what is older than 30 days, and a copy keeps
        // the sample's date.
        let copy = |to: PathBuf| {
            std::fs::copy(&sample, &to).unwrap();
            let file = std::fs::File::options().write(true).open(&to).unwrap();
            file.set_modified(std::time::SystemTime::now()).unwrap();
        };
        let leave = |rid: &str, target: &Path, open: bool| {
            copy(rdir.join(format!("{rid}.mp4")));
            let meta = json!({"path": target, "open": open, "started": chrono::Utc::now().to_rfc3339()});
            std::fs::write(rdir.join(format!("{rid}.json")), meta.to_string()).unwrap();
        };
        let target = lib.join("2026-11").join("Video 2026-11-14 09.00.00.mp4");
        leave("a", &target, true);
        leave("b", &lib.join("other.mp4"), false);
        // Nothing readable: not offered, and its files go.
        std::fs::write(rdir.join("c.json"), "{}").unwrap();
        std::fs::write(rdir.join("c.mp4"), b"not a video").unwrap();
        // A recording under way (its file still empty) is left alone.
        service(&core).live.lock().unwrap().push("d".into());
        std::fs::write(rdir.join("d.json"), "{}").unwrap();
        std::fs::write(rdir.join("d.mp4"), b"").unwrap();
        // A video without its notes is offered too, named by its time.
        copy(rdir.join("e.mp4"));

        let call = |id: &str, p: Value| core.call(Source::Ui, id, p, Some(Lang::Es));
        let list = call("editor.recovery_list", json!({})).unwrap();
        let items = list["items"].as_array().unwrap();
        assert_eq!(items.len(), 3, "{list}");
        assert!(rdir.join("d.json").exists() && rdir.join("d.mp4").exists());
        let e = items.iter().find(|i| i["id"] == "e").unwrap();
        assert!(e["name"].as_str().unwrap().starts_with("Video "), "{e}");
        // Asked again: the same items, not twice.
        let again = call("editor.recovery_list", json!({})).unwrap();
        assert_eq!(again["items"].as_array().unwrap().len(), 3);
        let a = items.iter().find(|i| i["id"] == "a").unwrap();
        assert_eq!(a["kind"], "video");
        assert_eq!(a["name"], "Video 2026-11-14 09.00.00");
        assert!(a["duration"].as_f64().unwrap() > 0.5, "{a}");
        assert!(a["thumbnail"]
            .as_str()
            .unwrap()
            .starts_with("data:image/png;base64,"));
        assert!(!rdir.join("c.mp4").exists() && !rdir.join("c.json").exists());
        assert!(!rdir.join("a.json").exists(), "the item took its place");

        // Recover: the MP4 where it would have been saved, opened.
        let restored = call("editor.recovery_restore", json!({"ids": ["a"]})).unwrap();
        assert!(target.exists());
        assert!(restored["documents"][0].is_string(), "{restored}");
        assert!(!rdir.join("a.mp4").exists());
        // Discard: its files go.
        call("editor.recovery_discard", json!({"ids": ["b", "e"]})).unwrap();
        assert!(!rdir.join("b.mp4").exists() && !rdir.join("e.mp4").exists());
        assert!(call("editor.recovery_list", json!({})).unwrap()["items"]
            .as_array()
            .unwrap()
            .is_empty());
    }
}
