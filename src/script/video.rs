//! `ctx.video`: the host API of a binding's `video = { … }` camera.

use std::sync::Arc;
use std::time::Duration;

use mlua::{Lua, Table, Value};

use super::sigrok::{lua_count, lua_duration, lua_err, only, runtime, table};
use super::{Sink, output_of};
use crate::deadline;
use crate::error::{DeskError, Result};
use crate::providers::Registry;
use crate::stream::{MJPEG, Tap};
use crate::video::{
    self, Backend, Camera, Container, Control, Encode, Grab, Image, Live, Pixel, Record, Source,
    VideoSpec,
};

/// What every `ctx.video` function needs: the device, its binding, the backends, the camera once
/// found, and the device's running stream when this call runs beside it.
#[derive(Clone)]
struct Call {
    device: String,
    spec: Option<VideoSpec>,
    providers: Arc<Registry>,
    tap: Option<Tap>,
    found: Arc<tokio::sync::Mutex<Option<(Backend, Camera)>>>,
    controls: Arc<tokio::sync::Mutex<Option<Vec<Control>>>>,
}

impl Call {
    /// The backend and the camera (found once per script).
    async fn camera(&self, function: &str) -> Result<(Backend, Camera)> {
        let spec = self.spec.clone().ok_or_else(|| {
            DeskError::ConfigInvalid(format!("{function}: this binding has no `video = {{ … }}`"))
        })?;
        let mut found = self.found.lock().await;
        if let Some(f) = found.as_ref() {
            return Ok(f.clone());
        }
        let backend = video::resolve(self.providers.configs(), self.providers.base_dir(), &spec)?;
        let camera = backend.locate(&spec).await?;
        *found = Some((backend.clone(), camera.clone()));
        Ok((backend, camera))
    }

    /// The camera's controls (asked once per script: they don't change).
    async fn controls(&self, function: &str) -> Result<Vec<Control>> {
        let (backend, camera) = self.camera(function).await?;
        let mut cached = self.controls.lock().await;
        if let Some(c) = cached.as_ref() {
            return Ok(c.clone());
        }
        let list = backend.controls(&camera.node.node).await?;
        *cached = Some(list.clone());
        Ok(list)
    }
}

fn ext(e: DeskError) -> mlua::Error {
    mlua::Error::external(e)
}

/// `ctx.video`: `info()`, `controls()`, `get{ … }`, `set{ … }`, `formats()`, `grab{ … }`,
/// `record{ … }`, `stream{ … }`, `freeze(on)` and `frozen()` for the binding's camera (and only that one). Without a
/// `video = { … }` binding, they fail with a config error.
pub(super) fn video_api(
    lua: &Lua,
    device: &str,
    spec: Option<VideoSpec>,
    providers: Arc<Registry>,
    tap: Option<Tap>,
) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    let call = Call {
        device: device.to_string(),
        spec,
        providers,
        tap,
        found: Arc::default(),
        controls: Arc::default(),
    };

    let c = call.clone();
    let info = lua.create_async_function(move |lua, _: Value| {
        let c = c.clone();
        async move {
            let (_, cam) = c.camera("ctx.video.info").await.map_err(ext)?;
            let r = lua.create_table()?;
            let n = &cam.node;
            r.set("node", n.node.as_str())?;
            r.set("card", cam.card.as_str())?;
            r.set("driver", cam.driver.as_str())?;
            r.set("bus_info", cam.bus_info.as_str())?;
            r.set("usb_vid", n.usb_vid)?;
            r.set("usb_pid", n.usb_pid)?;
            r.set("serial_number", n.serial_number.as_deref())?;
            r.set("manufacturer", n.manufacturer.as_deref())?;
            r.set("product", n.product.as_deref())?;
            r.set("usb_path", n.usb_path.as_deref())?;
            r.set("streaming", c.tap.is_some())?;
            Ok(r)
        }
    })?;
    t.set("info", info)?;

    let c = call.clone();
    let controls = lua.create_async_function(move |lua, _: Value| {
        let c = c.clone();
        async move {
            let list = c.controls("ctx.video.controls").await.map_err(ext)?;
            let out = lua.create_table()?;
            for k in list {
                let r = lua.create_table()?;
                r.set("name", k.name.as_str())?;
                r.set("type", k.kind.as_str())?;
                r.set("min", k.min)?;
                r.set("max", k.max)?;
                r.set("step", k.step)?;
                r.set("default", k.default)?;
                r.set("value", k.value)?;
                r.set("inactive", k.flags.iter().any(|f| f == "inactive"))?;
                r.set("flags", lua.create_sequence_from(k.flags.clone())?)?;
                let menu = lua.create_table()?;
                for (i, name) in &k.menu {
                    let item = lua.create_table()?;
                    item.set("index", *i)?;
                    item.set("name", name.as_str())?;
                    menu.push(item)?;
                }
                r.set("menu", menu)?;
                out.push(r)?;
            }
            Ok(out)
        }
    })?;
    t.set("controls", controls)?;

    let c = call.clone();
    let get = lua.create_async_function(move |lua, req: Value| {
        let c = c.clone();
        async move {
            let f = "ctx.video.get";
            let req = table(req, f, "ctx.video.get{ \"brightness\", \"contrast\" }")?;
            let mut names: Vec<String> = Vec::new();
            for v in req.sequence_values::<Value>() {
                let Value::String(s) = v? else {
                    return Err(runtime(f, "list control names like \"brightness\"".into()));
                };
                let s = s.to_string_lossy();
                video::check_control_name(&s).map_err(|m| runtime(f, m))?;
                if !names.contains(&s) {
                    names.push(s);
                }
            }
            if names.is_empty() {
                return Err(runtime(f, "name at least one control".into()));
            }
            let list = c.controls(f).await.map_err(ext)?;
            let mut kinds = Vec::new();
            for n in &names {
                let k = known(&list, n).map_err(|m| runtime(f, m))?;
                kinds.push(k.kind.clone());
            }
            let (backend, cam) = c.camera(f).await.map_err(ext)?;
            let values = backend.get(&cam.node.node, &names).await.map_err(ext)?;
            let out = lua.create_table()?;
            for ((name, v), kind) in values.into_iter().zip(kinds) {
                if kind == "bool" {
                    out.set(name, v != 0)?;
                } else {
                    out.set(name, v)?;
                }
            }
            Ok(out)
        }
    })?;
    t.set("get", get)?;

    let c = call.clone();
    let set = lua.create_async_function(move |_, req: Value| {
        let c = c.clone();
        async move {
            let f = "ctx.video.set";
            let req = table(req, f, "ctx.video.set{ brightness = 60 }")?;
            let list = c.controls(f).await.map_err(ext)?;
            let mut values: Vec<(String, i64)> = Vec::new();
            for pair in req.pairs::<Value, Value>() {
                let (k, v) = pair?;
                let Value::String(k) = k else {
                    return Err(runtime(f, "keys are control names like brightness".into()));
                };
                let k = k.to_string_lossy();
                video::check_control_name(&k).map_err(|m| runtime(f, m))?;
                let ctrl = known(&list, &k).map_err(|m| runtime(f, m))?;
                let n = control_value(ctrl, v).map_err(|m| runtime(f, m))?;
                ctrl.check(n).map_err(|m| runtime(f, m))?;
                values.push((k, n));
            }
            if values.is_empty() {
                return Err(runtime(f, "give at least one control and its value".into()));
            }
            values.sort();
            let (backend, cam) = c.camera(f).await.map_err(ext)?;
            backend.set(&cam.node.node, &values).await.map_err(ext)
        }
    })?;
    t.set("set", set)?;

    let c = call.clone();
    let formats = lua.create_async_function(move |lua, _: Value| {
        let c = c.clone();
        async move {
            let f = "ctx.video.formats";
            let (backend, cam) = c.camera(f).await.map_err(ext)?;
            let list = backend.formats(&cam.node.node).await.map_err(ext)?;
            let out = lua.create_table()?;
            for m in list {
                let r = lua.create_table()?;
                r.set("pixelformat", m.pixelformat)?;
                r.set("fourcc", m.fourcc)?;
                r.set("width", m.width)?;
                r.set("height", m.height)?;
                r.set("fps", m.fps)?;
                out.push(r)?;
            }
            Ok(out)
        }
    })?;
    t.set("formats", formats)?;

    let c = call.clone();
    let grab = lua.create_async_function(move |lua, req: Value| {
        let c = c.clone();
        async move {
            let f = "ctx.video.grab";
            let req = table(
                req,
                f,
                "ctx.video.grab{ into = ctx.output, width = 3840, height = 2160 }",
            )?;
            let Sink::File(out) = output_of(&req, f)? else {
                return Err(runtime(
                    f,
                    "`into` must be an action's ctx.output (a file)".into(),
                ));
            };
            let g = grab_request(&req).map_err(|m| runtime(f, m))?;
            let _suspended = deadline::suspend();
            let done = match &c.tap {
                Some(tap) => {
                    let backend = c.backend(f).map_err(ext)?;
                    video::grab(&backend, &c.device, Source::Stream(tap), &g, &out).await
                }
                None => {
                    let (backend, cam) = c.camera(f).await.map_err(ext)?;
                    video::grab(&backend, &c.device, Source::Camera(&cam), &g, &out).await
                }
            }
            .map_err(ext)?;
            let r = done_table(&lua, &done)?;
            r.set("format", g.image.name())?;
            r.set(
                "extension",
                if g.image == Image::Jpeg { "jpg" } else { "png" },
            )?;
            Ok(r)
        }
    })?;
    t.set("grab", grab)?;

    let c = call.clone();
    let record = lua.create_async_function(move |lua, req: Value| {
        let c = c.clone();
        async move {
            let f = "ctx.video.record";
            let req = table(
                req,
                f,
                "ctx.video.record{ into = ctx.output, duration = \"10s\" }",
            )?;
            let Sink::File(out) = output_of(&req, f)? else {
                return Err(runtime(
                    f,
                    "`into` must be an action's ctx.output (a file)".into(),
                ));
            };
            let rec = record_request(&req).map_err(|m| runtime(f, m))?;
            let _suspended = deadline::suspend();
            let done = match &c.tap {
                Some(tap) => {
                    let backend = c.backend(f).map_err(ext)?;
                    video::record(&backend, &c.device, Source::Stream(tap), &rec, &out).await
                }
                None => {
                    let (backend, cam) = c.camera(f).await.map_err(ext)?;
                    video::record(&backend, &c.device, Source::Camera(&cam), &rec, &out).await
                }
            }
            .map_err(ext)?;
            let r = done_table(&lua, &done)?;
            r.set("format", rec.container.name())?;
            r.set("extension", rec.container.name())?;
            r.set("container", rec.container.name())?;
            r.set("encode", rec.encode.name())?;
            r.set("duration", rec.duration.as_secs_f64())?;
            Ok(r)
        }
    })?;
    t.set("record", record)?;

    let c = call.clone();
    let freeze = lua.create_function(move |_, on: Value| {
        let f = "ctx.video.freeze";
        let Value::Boolean(on) = on else {
            return Err(runtime(
                f,
                "give true (freeze) or false (live again)".into(),
            ));
        };
        c.bound(f).map_err(ext)?;
        let Some(tap) = c.tap.as_ref().filter(|t| t.content == MJPEG) else {
            if !on {
                // Nothing runs, so nothing is frozen.
                return Ok(());
            }
            return Err(ext(DeskError::EndpointUnavailable {
                endpoint: c.device.clone(),
                message: format!(
                    "no live stream runs, so there is nothing to freeze: a freeze holds the \
                     picture of a running `{MJPEG}` stream (`desk stream {} <stream>`) and ends \
                     with it",
                    c.device
                ),
            }));
        };
        tap.freeze(on).map_err(|why| {
            ext(DeskError::EndpointUnavailable {
                endpoint: c.device.clone(),
                message: why,
            })
        })
    })?;
    t.set("freeze", freeze)?;

    let c = call.clone();
    let frozen = lua.create_function(move |_, _: Value| {
        c.bound("ctx.video.frozen").map_err(ext)?;
        Ok(c.tap.as_ref().is_some_and(|t| t.frozen()))
    })?;
    t.set("frozen", frozen)?;

    let c = call;
    let stream = lua.create_async_function(move |lua, req: Value| {
        let c = c.clone();
        async move {
            let f = "ctx.video.stream";
            let req = table(
                req,
                f,
                "ctx.video.stream{ into = ctx.output, width = 1920, height = 1080 }",
            )?;
            let Sink::Stream(out) = output_of(&req, f)? else {
                return Err(runtime(f, "`into` must be a stream's ctx.output".into()));
            };
            let live = live_request(&req).map_err(|m| runtime(f, m))?;
            let _suspended = deadline::suspend();
            let (backend, cam) = c.camera(f).await.map_err(ext)?;
            let n = video::stream(&backend, &c.device, &cam, &live, &out)
                .await
                .map_err(ext)?;
            let r = lua.create_table()?;
            r.set("images", n)?;
            Ok(r)
        }
    })?;
    t.set("stream", stream)?;
    Ok(t)
}

impl Call {
    /// Fails like every `ctx.video` function without a `video = { … }` binding.
    fn bound(&self, function: &str) -> Result<()> {
        match self.spec {
            Some(_) => Ok(()),
            None => Err(DeskError::ConfigInvalid(format!(
                "{function}: this binding has no `video = {{ … }}`"
            ))),
        }
    }

    /// The backend alone (a grab from the running stream doesn't look for the camera).
    fn backend(&self, function: &str) -> Result<Backend> {
        let spec = self.spec.clone().ok_or_else(|| {
            DeskError::ConfigInvalid(format!("{function}: this binding has no `video = {{ … }}`"))
        })?;
        video::resolve(self.providers.configs(), self.providers.base_dir(), &spec)
    }
}

fn done_table(lua: &Lua, d: &video::Done) -> mlua::Result<Table> {
    let r = lua.create_table()?;
    r.set("bytes", d.bytes)?;
    r.set("width", d.width)?;
    r.set("height", d.height)?;
    r.set("fps", d.fps)?;
    r.set("pixelformat", d.pixelformat)?;
    r.set("from", d.from)?;
    r.set("frames", d.frames)?;
    Ok(r)
}

fn known<'a>(list: &'a [Control], name: &str) -> std::result::Result<&'a Control, String> {
    list.iter().find(|c| c.name == name).ok_or_else(|| {
        format!(
            "the camera has no control `{name}` (it has: {})",
            list.iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )
    })
}

/// A value from Lua for a control: a whole number, a boolean (for a boolean control) or a menu
/// item's name.
fn control_value(c: &Control, v: Value) -> std::result::Result<i64, String> {
    match v {
        Value::Integer(i) => Ok(i),
        Value::Number(n) if n.fract() == 0.0 && n.abs() < 9.0e15 => Ok(n as i64),
        Value::Boolean(b) if c.kind == "bool" => Ok(i64::from(b)),
        Value::String(s) if c.kind == "menu" => {
            let s = s.to_string_lossy();
            c.menu_index(&s)
                .ok_or_else(|| format!("`{}` has no item \"{s}\"", c.name))
        }
        other => Err(format!(
            "`{}` takes a whole number{}, not {}",
            c.name,
            match c.kind.as_str() {
                "bool" => " or a boolean",
                "menu" => " or an item's name",
                _ => "",
            },
            other.type_name()
        )),
    }
}

fn get_str(t: &Table, k: &str) -> std::result::Result<Option<String>, String> {
    match t.get::<Value>(k).map_err(lua_err)? {
        Value::Nil => Ok(None),
        Value::String(s) => Ok(Some(
            s.to_str()
                .map_err(|_| format!("`{k}` must be text"))?
                .to_string(),
        )),
        other => Err(format!("`{k}` must be a string, not {}", other.type_name())),
    }
}

/// `width` and `height`: both or neither.
fn size_of(t: &Table) -> std::result::Result<Option<(u32, u32)>, String> {
    let px = |k: &str| -> std::result::Result<Option<u32>, String> {
        let v = t.get::<Value>(k).map_err(lua_err)?;
        if v.is_nil() {
            return Ok(None);
        }
        let n = lua_count(k, &v)?;
        u32::try_from(n)
            .ok()
            .filter(|n| *n <= 65535)
            .map(Some)
            .ok_or_else(|| format!("`{k}` is too large"))
    };
    match (px("width")?, px("height")?) {
        (Some(w), Some(h)) => Ok(Some((w, h))),
        (None, None) => Ok(None),
        _ => Err("give both `width` and `height`, or neither (the largest size)".into()),
    }
}

fn pixel_of(t: &Table) -> std::result::Result<Pixel, String> {
    match get_str(t, "pixelformat")? {
        None => Ok(Pixel::Mjpeg),
        Some(s) => Pixel::parse(&s),
    }
}

fn fps_of(t: &Table) -> std::result::Result<Option<f64>, String> {
    match t.get::<Value>("fps").map_err(lua_err)? {
        Value::Nil => Ok(None),
        Value::Integer(i) if i > 0 => Ok(Some(i as f64)),
        Value::Number(n) if n > 0.0 && n.is_finite() => Ok(Some(n)),
        _ => Err("`fps` must be a number above 0".into()),
    }
}

fn grab_request(t: &Table) -> std::result::Result<Grab, String> {
    only(
        t,
        &[
            "into",
            "width",
            "height",
            "pixelformat",
            "format",
            "skip",
            "timeout",
        ],
    )?;
    let image = match get_str(t, "format")? {
        None => Image::Jpeg,
        Some(s) => Image::parse(&s)?,
    };
    let skip = skip_of(t)?;
    let timeout = match t.get::<Value>("timeout").map_err(lua_err)? {
        Value::Nil => video::GRAB_TIMEOUT,
        v => lua_duration("timeout", &v)?,
    };
    Ok(Grab {
        pixel: pixel_of(t)?,
        size: size_of(t)?,
        image,
        skip,
        timeout,
    })
}

/// `skip`: frames dropped first, 0 to 1000.
fn skip_of(t: &Table) -> std::result::Result<u32, String> {
    Ok(match t.get::<Value>("skip").map_err(lua_err)? {
        Value::Nil => 0,
        Value::Integer(0) => 0,
        Value::Number(0.0) => 0,
        v => {
            let n = lua_count("skip", &v)
                .map_err(|_| "`skip` must be a whole number of frames, 0 or more".to_string())?;
            u32::try_from(n)
                .ok()
                .filter(|n| *n <= 1000)
                .ok_or("`skip` is at most 1000 frames")?
        }
    })
}

fn record_request(t: &Table) -> std::result::Result<Record, String> {
    only(
        t,
        &[
            "into",
            "width",
            "height",
            "pixelformat",
            "fps",
            "duration",
            "container",
            "encode",
            "skip",
            "timeout",
        ],
    )?;
    let duration = match t.get::<Value>("duration").map_err(lua_err)? {
        Value::Nil => {
            return Err("`duration` is required: how long to record (ms or \"10s\")".into());
        }
        v => lua_duration("duration", &v)?,
    };
    if duration > Duration::from_secs(24 * 3600) {
        return Err("`duration` is at most 24 h".into());
    }
    let container = match get_str(t, "container")? {
        None => Container::Mkv,
        Some(s) => Container::parse(&s)?,
    };
    let encode = match get_str(t, "encode")? {
        None => Encode::Copy,
        Some(s) => Encode::parse(&s)?,
    };
    let timeout = match t.get::<Value>("timeout").map_err(lua_err)? {
        Value::Nil => Record::default_timeout(duration),
        v => lua_duration("timeout", &v)?,
    };
    let r = Record {
        pixel: pixel_of(t)?,
        size: size_of(t)?,
        fps: fps_of(t)?,
        duration,
        container,
        encode,
        skip: u64::from(skip_of(t)?),
        timeout,
    };
    r.check()?;
    Ok(r)
}

fn live_request(t: &Table) -> std::result::Result<Live, String> {
    only(t, &["into", "width", "height", "pixelformat", "fps"])?;
    Ok(Live {
        pixel: pixel_of(t)?,
        size: size_of(t)?,
        fps: fps_of(t)?,
    })
}
