-- Driver for the Bresun 4K Max microscope camera (USB "HH-4K MAX"), a UVC camera reached through
-- V4L2 (`ctx.video`: v4l2-ctl for its controls, ffmpeg for images, recordings and the live view).
--
-- Its USB id 0ac8:3420 is a generic one that other cheap cameras use too, so open() checks the
-- V4L2 card name first and refuses any other camera.
--
-- Left out on purpose (../README.md): hue, gamma and backlight compensation. This firmware uses
-- gamma and hue as a mailbox to private registers (gamma selects a register, hue carries its
-- value) and backlight compensation as the channel of its firmware flashing protocol; writing
-- them is not image tuning, and the system channel can reboot the camera or reprogram its USB id.

PARAMS = {
  card = { type = "string", required = true, doc = "the camera's V4L2 card name (v4l2-ctl --info)" },
}

-- Settings -> V4L2 controls that are plain numbers or booleans.
local CONTROLS = {
  brightness = "brightness",
  contrast   = "contrast",
  saturation = "saturation",
  gain       = "gain",
  sharpness  = "sharpness",
  focus      = "focus_absolute",
  autofocus  = "focus_automatic_continuous",
}

-- power_line_frequency's menu.
local FLICKER = { [0] = "off", [1] = "50hz", [2] = "60hz" }
local FLICKER_INDEX = { off = 0, ["50hz"] = 1, ["60hz"] = 2 }

-- auto_exposure's menu (UVC): 1 manual, 3 aperture priority (the camera sets the exposure time).
local MANUAL, AUTO = 1, 3

-- exposure_time_absolute counts 100 µs.
local EXPOSURE_STEP = 100e-6

local READ = { "brightness", "contrast", "saturation", "gain", "sharpness", "focus_absolute",
               "focus_automatic_continuous", "power_line_frequency", "auto_exposure",
               "exposure_time_absolute" }

function open(ctx)
  local info = ctx.video.info()
  if info.card ~= ctx.params.card then
    error(string.format("%s is \"%s\", not a Bresun 4K Max (\"%s\"): check the binding",
      info.node, info.card, ctx.params.card))
  end
end

function read(ctx)
  local v = ctx.video.get(READ)
  local out = {}
  for setting, control in pairs(CONTROLS) do
    out[setting] = v[control]
  end
  out.flicker = FLICKER[v.power_line_frequency]
  if v.auto_exposure == MANUAL then
    out.auto_exposure = "manual"
  elseif v.auto_exposure == AUTO then
    out.auto_exposure = "auto"
  end
  out.exposure = v.exposure_time_absolute * EXPOSURE_STEP
  out.freeze = ctx.video.frozen()
  return out
end

-- The control's menu items by index, or nil.
local function menu_of(ctx, name)
  for _, c in ipairs(ctx.video.controls()) do
    if c.name == name then
      local items = {}
      for _, m in ipairs(c.menu) do items[m.index] = m.name end
      return items, c
    end
  end
end

function set(ctx, name, value)
  if CONTROLS[name] then
    ctx.video.set{ [CONTROLS[name]] = value }
  elseif name == "flicker" then
    ctx.video.set{ power_line_frequency = FLICKER_INDEX[value] }
  elseif name == "auto_exposure" then
    -- The camera lists only "Manual Mode" as a choice, although it starts in auto: once in
    -- manual, V4L2 would refuse to switch back (until the camera is plugged in again).
    local items = menu_of(ctx, "auto_exposure") or {}
    local want = value == "auto" and AUTO or MANUAL
    if not items[MANUAL] or not items[AUTO] then
      error("the camera doesn't offer both auto and manual exposure (only: "
        .. (items[MANUAL] or items[AUTO] or "nothing")
        .. "), so a switch could not be undone: left as it is")
    end
    ctx.video.set{ auto_exposure = want }
  elseif name == "freeze" then
    -- desk holds the live stream's last image; the camera itself keeps streaming.
    ctx.video.freeze(value)
  elseif name == "exposure" then
    local _, c = menu_of(ctx, "exposure_time_absolute")
    if c and c.inactive then
      error("the camera sets the exposure itself while auto_exposure is auto")
    end
    local steps = math.floor(value / EXPOSURE_STEP + 0.5)
    ctx.video.set{ exposure_time_absolute = steps }
  else
    error("unknown setting " .. name)
  end
end

local function size(resolution)
  if not resolution then return nil, nil end
  local w, h = string.match(resolution, "^(%d+)x(%d+)$")
  return tonumber(w), tonumber(h)
end

function action(ctx, name, args)
  local width, height = size(args.resolution)
  if name == "snapshot" then
    local r = ctx.video.grab{
      into = ctx.output, width = width, height = height, pixelformat = args.pixelformat,
      format = args.format, skip = args.skip,
    }
    return {
      format = r.format, extension = r.extension, resolution = r.width .. "x" .. r.height,
      pixelformat = r.pixelformat, from = r.from,
    }
  elseif name == "record" then
    local r = ctx.video.record{
      into = ctx.output, width = width, height = height, pixelformat = args.pixelformat,
      fps = args.fps, duration = args.duration * 1000, container = args.container,
      encode = args.encode, skip = args.skip,
    }
    return {
      format = r.format, extension = r.extension, resolution = r.width .. "x" .. r.height,
      fps = r.fps, pixelformat = r.pixelformat, encode = r.encode, from = r.from,
      frames = r.frames,
    }
  end
  error("unknown action " .. name)
end

function stream(ctx, name, args)
  local width, height = size(args.resolution)
  ctx.video.stream{ into = ctx.output, width = width, height = height, pixelformat = "mjpeg" }
end
