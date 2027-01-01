# Changelog

All notable changes to Freya NLE are documented in this file.

## [Unreleased]

### Added
- AviUtl project files (`.aup`) open as projects. **File → Open AviUtl Project File…**
  reads AviUtl's binary project container, keeps every scene with its own frame size and
  length, and translates each scene's objects, effects, trackbar animation and
  script-backed effects through the same importer an object file uses. Effects without a
  confirmed translation, and objects whose script the configured package does not carry,
  stay disabled placeholders with their values and payload; other plugins' project blocks
  are skipped. Scene layer names and their hide/lock flags are kept, the project's BPM
  grid becomes each scene's grid, opening selects the scene that was being edited, and
  dropping a `.aup` file on the timeline opens it like the menu command. Strings are
  decoded with the code page the project was written in (Shift JIS or GBK). Dialog
  buttons such as `参照ファイル` are not mistaken for parameters, colours keep their
  channel order, script ids and directory filters keep their two short fields, and a
  midpoint section inherits its effect state from the first section. See the
  [developer notes](https://aviqtl.gt610.dpdns.org/developer/aup-project-files).
- AviUtl2 project files (`.aup2`) open too. **File → Open AviUtl2 Project File…** reads
  AviUtl2's text project format, keeps the scene AviUtl2 was showing, and translates text,
  figure, image, video and audio objects plus the standard drawing transform; other
  filters are kept as disabled placeholders with their raw items. Values animated with
  linear, ease-in-out or instant motions become two-keyframe segments; bezier, repeated,
  random and rotational motions import at their first frame with the raw value kept.
  Colour correction, monochrome, blur, mosaic, clipping, outline, drop shadow, directional
  blur, diagonal clipping and fade translate directly; filters whose parameter model differs
  stay disabled placeholders with their raw items. AviUtl2's `clipping.upper` flag becomes clip-by-upper,
  the remaining object routing flags are kept verbatim on the clip, and a combined
  `映像再生` media object imports as video (its audio stream is reported as not imported).
  Group and camera control filter objects become control clips with their position,
  target, tilt, field of view and layer count; an object frame that carries section
  boundaries keeps its full span. Other filter objects become frame-buffer clips that
  capture the composition below and run their filters over it; diagonal clipping joins
  the translated filters. Animation entries from the configured AviUtl2 package
  (`script.anm2`) run through the script sandbox: their labelled items become the
  trackbar/checkbox values the entry reads, attached to the media object or, as a filter
  object, to a frame-buffer clip. Twenty-two of the 29 entries in the shipped AviUtl2 2.0
  package evaluate with their default items; `--value`/`--select` items arrive through the
  dialog block and pixel-reading entries use the raster retry. The rest need a pixel shader
  or a filter this runtime does not carry and fail with a named error.
  `obj.getinfo("filter")` reports whether a script runs as a filter object. See the
  [developer notes](https://aviqtl.gt610.dpdns.org/developer/aup2-project-files).

### Fixed
- Disabled AviUtl2 placeholder effects now show their preserved `aup2Items`
  parameters as read-only rows in object settings. The values were already kept
  in the project, but the panel only expanded classic `exoTracks` and `exoChecks`
  groups, so an unmapped filter appeared with no settings at all.
- Each open project keeps its own timeline zoom and scroll offsets. Panning a
  long project past its end no longer leaves a shorter tab selected with an
  empty-looking timeline view. The project tab strip also scrolls the newly
  selected tab into view when more than five projects overflow the strip.
- Choosing Editing, Animation or Audio layout from the merged workspace now
  leaves merged mode as well: the inline preview is removed, the standalone
  preview window returns, and the menu offers "Merge workspace" again.
- Merging the workspace after starting with a short timeline restores the
  preview pane's remembered height instead of leaving it at the 120px minimum.
  The requested height is kept separately from the window-clamped visible pane,
  so growing the window reveals the preview rather than freezing the startup
  clamp.
- Layer visibility/lock indicators, effect drag handles and the Objects panel's
  object-kind icons are now vector images instead of font glyphs that could show
  as empty replacement squares. Visibility uses an eye/eye-off pair and locked
  layers show a padlock, coloured from the active theme.
- The Objects panel now refreshes the objects at the current frame and its kind
  filter while seeking, scrubbing, stepping frames or playing, instead of keeping
  the rows from the last full window sync.
- The export dialog's "Batch Output" heading, the object-kind filter label and
  the palette controls now have Simplified Chinese and Japanese translations
  instead of falling back to English. Parameterised accessibility labels such
  as "Recover {}", the version-history actions and the plain "Save" action are
  translated too. A unit test checks every `@tr` message in the Slint sources,
  including contextual and parameterised forms, against both catalogs.
- Switching the theme now also updates the Layer Settings, mark-note and
  version-history dialogs. Those three windows were missing from the live
  theme refresh, so they kept the previous theme (for example a dark Layer
  Settings dialog over a light timeline).
- Lowering the timeline zoom limits now clamps the remembered view of every
  open project, including inactive tabs, and restoring a view stays within
  the active limits instead of undoing the clamp on the next window sync.
- Dragging the built-in scrollbars in the timeline, ruler or layer column now
  updates the project's remembered pan/scroll position too, so selecting a
  clip or syncing the window no longer jumps the view back.
- Import notes for ExEdit scripts rejected by the source budget now keep
  script names containing spaces intact and translate the known budget
  reasons in both Simplified Chinese and Japanese.
- Effect display names containing `: ` now preserve the full name when a
  known diagnostic is translated, and the Japanese budget reason uses the
  attributive form `超えている` before `ため`.
- When the window widens or the timeline's content or layer list shrinks, an
  out-of-range horizontal or vertical scroll offset is clamped and reported
  back to the active project, so the remembered view matches the displayed
  position and a later selection or project switch does not jump away.
- AviUtl2 text objects import their horizontal `文字揃え` choice (left, centre,
  right or justified); vertical-writing labels stay at the default and remain
  available in the original items.
- Recovery no longer lists snapshots belonging to projects that are still open.
  Those live snapshots were being shown as "recovered after an abnormal
  interruption" when the launcher was opened from File → New Project.
- Import report notes and the clean "Export complete" result are shown in
  Simplified Chinese and Japanese. Imported effect names, script names and
  technical identifiers stay verbatim; an unrecognised diagnostic is left
  unchanged rather than partly rewritten.
- Timeline audio decoders now carry the source file's modified time and length;
  replacing an audio file at the same path reopens the decoder and updates script
  audio on the next preview mix while ordinary edits keep the warm decoder. A
  decoder cached while metadata was unavailable also reopens once the stamp appears.
- Audio-only group targets no longer run visual animation scripts, and the live
  preview drains a completed same-project frame before an edit invalidates pending
  work. The preview omission log dedupe set is bounded.
- A normal-return animation script whose transform is rejected as non-finite now
  records the same omission as other script failures. Preview omission logs are
  deduplicated for the current source revision and scene.
- Review follow-up: group animations run only on their covered targets (not on the
  control clip itself) and report runtime/invalid script failures as export omissions;
  live preview now logs the same omissions. Group control scale multiplies the target's
  scale, timed and untimed script transform queries share one pre-basic-effect stage,
  scene equality memoizes shared capture pairs, and cached video decoders are evicted
  when the file's stamp changes.
- Animation script budget exhaustion is now carried from `SceneFramePlan` through
  `PreviewPlanner.omitted_animation`, so desktop export fails instead of encoding a
  frame with silently missing animations. Same-project source revisions reject pending
  older decode generations while retaining caches, and image-cache hits verify the
  file's modification time and size so a replaced image at the same path is reread.
- Frame-buffer captures and clipping masks now share Arc-backed scene trees instead of
  cloning each captured subtree. Decoding is memoized per shared scene, nested textures
  are rendered once per compose generation, and script/video-path scans visit shared
  captures once. A regression test with alternating clipped objects and frame buffers
  bounds both the retained preview/decoded node counts.
- Review follow-up: inherited section queries now use the target clip's midpoint
  origins before applying the clock offset; frame-buffer captures preserve lower
  sources' clipping masks; and source changes submit a fresh preview request so a
  relinked file retries even when the planned scene compares equal.
- Review fixes for the ExEdit work: imported standalone filter objects mark their frame
  buffers as replacements so the unfiltered lower sources are not drawn a second time;
  `exo_rotation` works without a separate transform; inherited effect indices clear
  disabled originals; inherited track queries use the control-relative clock; absent
  `sameGroupOnly` keeps the legacy layer-range behavior; shadow strength uses percent
  units; Chinese 反転 flag aliases work; ripple is a sequential pass with the node's
  clock; the import report closes with the app; waveform rows compare values and are
  cleared when the project instance changes.
- Preferences now has an AviUtl compatibility section with a folder picker for an
  installed AviUtl package. The classic ExEdit script bodies (exedit.anm and the
  script folder) are read from that folder by the next import; there was previously
  no way to configure the package root without editing settings.json by hand.
- Standalone ExEdit 基本効果 `座標` filter objects import as frame-buffer clips with a
  transform, applying to the composition below them.
- ExEdit 基本効果 `回転` now adds to the object's rotation (directly or through a
  group control). `拡大率` is an additive `exo_zoom` effect whose separate X and Y
  stretch tracks are re-encoded into Freya's uniform scale plus aspect, so non-uniform
  and animated axis factors are kept. Sample import: translated 535 → 545,
  placeholders 89 → 79.
- The Japanese ExEdit `シャドー` filter (and its `濃さ` track) now resolves through
  the existing shadow mapping; previously only the Chinese and English aliases were
  recognized and Japanese object files stayed placeholders.
- The classic ExEdit `反転` filter now maps its five checkboxes (上下, 左右, 輝度,
  色相, 透明度) to the existing `aviutl_invert` renderer instead of becoming a
  placeholder. It is not used by the sample, so its counts are unchanged.
- Classic ExEdit 波紋 (base mode) imports as `exo_ripple` and renders with its pixel
  units: 中心X/Y is a screen-relative centre, 幅 the wavelength, 高さ the radial
  amplitude and 速度 the outward speed. 波紋数/間隔/増幅減衰回数 (advanced mode) stay
  a disabled placeholder. Sample import: translated 545 → 553, placeholders 79 → 71.
- The グループ制御 `同じグループのオブジェクトを対象にする` checkbox is imported and
  honored: when on, a group control only targets objects with its own native group id
  (an ungrouped control targets ungrouped objects). The imported clip group is now
  carried into cached layer evaluation, and `.aup` project imports map each source
  `exoGroup` number to a fresh native group id per scene, so the checkbox can tell
  members apart on that path too.
- The グループ制御 `上位グループ制御の影響を受ける` checkbox now has effect: a group
  control with it off blocks group controls above it for the layers it covers (both
  transforms and inherited filters). It is imported from the old `.aup`/`.exo` checkbox
  and exposed on the GroupControl object for native projects.
- A グループ制御's extra filters now reach the layers it controls: each frame, active
  group controls' colour shift, fade, blur and animation scripts are merged into every
  covered layer's effect stack. Group scripts keep the control's own trackbars and
  filter stack while running with the target's object identity and time. This closes
  the last gap that kept the imported sample's 61 animation scripts from animating.
- Classic AviUtl imports translate グループ制御 objects into GroupControl clips. The
  対象レイヤー数 comes from an object file's `range=` or the first little-endian i32
  of the project's filter extension block; X/Y/Z, scale and the three rotations keep
  their tracks. `アニメーション効果` entries with an empty name now resolve the script
  by their exedit.anm index from the configured AviUtl package instead of becoming
  placeholders.
- `色ずれ` is translated as a colour-shift effect: ずれ幅/角度/強さ keep their tracks and
  the six type variants select which two RGB channels move in opposite directions.
  The sample's 101 colour-shift filters are no longer placeholders (translated goes
  426 → 527, notes 198 → 97 before scripts are configured).
- A filter effect object in an AviUtl object or project file imports as a frame-buffer
  clip carrying that filter, instead of being treated as an unknown media object. A
  filter such as 放射ブラー now applies to the layers below it.
- Import notes now distinguish a built-in ExEdit capability that is not ported yet
  (group/camera control objects, 波紋, ワイプ, …) from an effect with no Freya
  counterpart at all, so a preserved item no longer implies the feature is impossible.
- HEVC exports in MP4 use the `hvc1` sample entry instead of FFmpeg's default `hev1`,
  which QuickTime reports as an incompatible format. H.264 exports were unaffected.
- Reaching the end of the timeline pauses playback without moving the playhead, and
  that state change is now reported to the window. Previously the transport controls
  could stay on their "playing" state at the end, so pressing pause did nothing.
- Import reports open in a scrollable window with a reachable Close button instead of
  the native message box, which grew past the screen when an AviUtl project had
  hundreds of notes and left only Enter able to dismiss it. Repeated notes are
  grouped with a count, so a 237-object import shows a handful of lines rather than
  hundreds of identical ones. The window also follows the configured light/dark
  theme instead of always starting from the system appearance.
- Timeline layers stack like AviUtl again: layer 1 is at the back and every higher
  number is drawn over it. The compositor sorted equal-depth layers in the opposite
  order, so an object on layer 2 appeared behind the one on layer 1.
- Preview redraw and audio waveforms keep up with an object-settings drag. The preview
  decoder was reset on every document revision, discarding each in-flight frame, and
  the waveform cache was cleared and rebuilt on every revision as well. The decoder
  is now reset only when the project changes, and waveforms rebuild once the document
  has settled, keeping the previous bars visible meanwhile.
- A modifier key pressed on its own no longer runs the shortcut whose control character
  shares its key code. On macOS a bare Command press was read as Ctrl+Q and quit the
  application without logging anything. A modifier press is now recognized only when
  it is the press that turns the modifier on; the chord letter and auto-repeat keep
  their shortcuts.
- AviUtl object and project imports no longer read the object-file `overlay` marker as
  clip-by-upper-object. ExEdit writes `overlay=1` for every media or media-filter object
  and marks 上のオブジェクトでクリッピング with its own `clipping=1`; ordinary imported
  objects were being clipped by the object on the layer above.

## [0.9.0] - 2026-12-22

0.9 runs ExEdit's own scripts. A custom object or animation effect whose Lua the
configured AviUtl package carries now evaluates its own code every frame instead
of importing as a read-only placeholder, and the draws it emits are composited
under the object's transform and effect stack. Scripts reach the pixels, the
timeline audio and local movie frames through the same sandbox the `.tra` motions
proved, so a large part of the classic corpus produces a picture.

### Added
- ExEdit scripts run. A `.exo` object whose own filter is カスタムオブジェクト /
  自定义物件 imports as a running script clip. アニメーション効果 filters also
  run when the configured AviUtl package carries the script. Evaluation is
  per-frame Lua 5.1 in a budgeted
  sandbox (the contract the `.tra` motion runtime proved), and the draws
  rasterize to a scene-sized texture under the object's own transform and effect
  stack.
  - Imported controls keep declared defaults and editable keyframe ranges. Nonzero
    integer checkboxes, including `100`, also work in older saved projects.
  - Declared `nil` dialog defaults remain nil rather than becoming the string
    `"nil"`, and `obj.load` with an omitted type treats a single non-keyword
    string as text, so computed labels and message strings can be drawn.
    After a text load, `obj.w`/`obj.h` report the measured text texture size in
    the renderer and preview planning paths, using the current font, speed/time
    prefix, spacing and decorations. Vertical text (`align >= 9`) still leaves
    these fields at zero; the size follows Freya's font layout rather than
    Windows GDI rounding.
  - Scripts can read base coordinates, camera parameters, current trackbars and
    time-sampled transforms including expressions. Supported drawing calls work
    with or without the `obj.` prefix. Preview reports image load success to Lua
    and accepts Windows-style relative paths. Text alignment 0–8 uses both axes.
  - `getpixeldata` returns compact RGBA userdata. `putpixeldata` updates the
    current image for subsequent reads, draws, textured quads and buffer copies
    without changing earlier draws. Buffer reads replay prior draws and copies.
    Figure, text and buffer reads share one raster retry and the layer's
    instruction budget.
  - `load("framebuffer")`, `copybuffer` and `pixeloption` can sample the
    composite of earlier layers and preceding draws. Single-pixel reads and
    writes select the object or frame independently. Frame writes stay in
    screen coordinates, including in scaled previews and video exports.
  - `getaudio` reads the timeline mix (`audiobuffer`) or a local media file
    as signed mono PCM, a frequency spectrum or 1,024 Fourier bins. Files use
    the object's time and the source sample rate. Video exports share the
    same timeline mix block between script drawing and audio encoding.
  - `load("movie", path[, time, alpha])` draws frames from local video files,
    selecting the nearest source frame at object time or explicit seconds.
    It reports frame dimensions and duration, and can keep a source alpha
    channel. Distinct decoded frames are bounded per layer and cached across
    pixel retries.
  - Animation effects can change the transform, filter the input, draw or
    edit pixels. Failed raster passes leave the original layer intact.
    ExEdit2 scripts and scripts over the import limits remain placeholders.
  - Animation effects on one object share Lua globals, loaded modules and a
    random stream within each frame. Mobject's receiver can read its point,
    and later scripts can use values computed from pixels or audio. Retrying
    a read does not advance script counters or random numbers twice.
    Cached `require` calls look for new modules in the current script's
    directories. Invalid input or an exhausted Lua budget resets the stack's
    shared state.
  - A script can produce up to 16,384 draws and 1,024 effect calls per layer
    evaluation, leaving room for dense procedural meshes and colour ramps
    while the instruction budget still bounds each frame. Classic has no
    per-frame draw cap, and a preset that stamps thousands of figures across
    the scene width (a dense procedural preset draws eight curves) was cut off
    at the old 4,096 limit and rendered nothing.
  - Classic `rand` returns integers including both endpoints. Negative seeds
    share the classic sequence; other seeds use Freya clip IDs.
  - Classic `发光`/`発光`/`Emission` is the thresholded diffusion filter, with
    `扩散度` accepted as its radius key. `辉光`/`グロー`/`Glow` is a separate
    filter and remains unsupported rather than being approximated by emission.
  - `obj.setoption("blend", …)` follows ExEdit's own conversion: a numeric
    string counts as a mode, fractions truncate, values clamp to the stored
    four bits, and a nil, boolean or table value leaves the current mode alone
    instead of failing the script. An `obj.effect` parameter is read the same
    way, so text that is not a number selects zero. `obj.load` with no type and
    `obj.setfont` with no name return without touching the object, as do a
    pathless `obj.load("image" | "movie")` (which clears the image so later
    filters act on it), instead of aborting the script.
  - `dofile(path)` runs a Lua helper from the script's own directory or the
    package's script directory and returns its results, the way ExEdit's base
    library does. Reads stay inside those two roots, so a path that resolves
    elsewhere is refused instead of executed.
  - `obj.setoption("antialias", 0)` turns edge smoothing off for the draws that
    follow it, and any other value turns it back on. The default stays smooth.
    `obj.setoption("culling", 1)` drops the back face of an `obj.drawpoly`
    quad, where a clockwise vertex order is the front face. The other object
    options (`billboard`, `shadow`, `focus_mode`) are recorded but do not
    change the 2D picture yet.
  - `obj.drawpoly` reads its trailing argument as ExEdit does: a 12-bit
    transparency, so `0` is opaque and `1` is clear. A partial texture
    coordinate list is accepted and leaves the unnamed corners at zero, where
    it used to fail the evaluation. Every argument is read like `lua_tonumber`,
    so a table or string counts as zero instead of erroring: a script that
    passes a vertex list records a degenerate quad, and a face with no area
    paints nothing rather than failing the object's other draws. Classic's
    rasterizer leaves those pixels untouched for the same reason.
  - Custom objects can apply object-space filters to a loaded image before
    drawing or copying it: blur, mask, noise, edge detection, bevel, sharpen,
    border and border blur, polar transform, raster, resize, expand, image
    loop, mirror, radial blur, clipping, mosaic, inversion, colour correction
    and gradients.
    These CPU approximations run once per call, and the filtered image is reused
    across the frame's draws. Filters outside that set, non-affine or
    nonzero-depth textured quads and native DLL calls remain unsupported.
- Set `aviutlPackageRoot` in Freya's JSON settings to the absolute path of an
  AviUtl package. When importing `.exo`, Freya reads the package's ExEdit script
  declarations (including ExEdit2 variants) to label preserved trackbars and
  checkboxes. For a classic package with a known code page, set the optional
  `aviutlPackageCodePage` to `932` (Japanese) or `936` (Simplified Chinese).
  Otherwise Freya detects the script encoding. The import reports directory
  access errors and warns when the scan or description limit leaves metadata
  out. Original values are kept, and placeholders remain read-only.
- Ordinary `uf_easing` motions map their curve IDs to the corresponding native
  easing names. The other `uf_easing` modes do not treat their parameters as
  curve IDs.
- Supported two-point `.tra` motions are imported as editable keyframes, with
  bounded sampling for longer clips. Lua module search is limited to the motion's
  directory and the configured package's script directory. A missing script,
  unsupported context (such as a midpoint chain), or exhausted budget falls
  back to native interpolation and preserves the original motion data.
  No AviUtl files are written.

### Fixed
- An export stops on the first frame whose animation cannot be replayed instead
  of encoding that frame with the animation missing and reporting success.
  Preview keeps showing the warning and the layer as it is.

### Known issues

Measured against a reference AviUtl package: 1,034 script entries, 549 evaluate, 311
report a runtime error and 3 exhaust the instruction allowance. Of the 292
entries that emit draws, 227 rasterize; the rest are the limits below, each
measured rather than guessed.

- A `obj.drawpoly` face with a non-zero z is refused, and the refusal fails the
  object's entire raster pass, so an object that mixes depth-bearing and
  zero-depth faces renders nothing (61 entries). ExEdit copies the four (x, y, z)
  corners into its object and hands them to AviUtl's frame-buffer draw, where the
  projection happens; Freya's raster has no camera and no perspective texture
  mapping yet.
- Lua globals do not span a script file's entries. Classic runs every object
  that uses one script file in a single Lua state, which is why sections share
  helpers (`Tools`, `ap21Objects`, `GVA`, the `Bezier_flow` table) and reset
  them with `if obj.index==0 then ... end`. Freya evaluates each entry on its
  own, so a section that only uses another section's setup reports nil. This is
  most of the remaining runtime errors.
- Native DLL modules are unavailable. `package.loadlib` and the native modules
  that ship with the corpus cannot be loaded, so scripts that draw only through
  them produce nothing.
- Mobject point reads are missing from draw scripts: `obj.getpoint` answers in
  `.tra` motions but is nil here, so the multi-point presets (Mobject,
  多锚点贝塞尔) cannot query their points.
- Some object options are recorded but do not change the 2D picture:
  `billboard`, `shadow`, `focus_mode` and `setoption("camera_param")` writes,
  and blend modes 10-15 have no drawing mode to map onto.
- These entry points are accepted but do nothing: `obj.filter` (a whole-screen
  effect object), `obj.getfont`, `obj.setcolor`, `obj.setregion`,
  `obj.multiobject` and `obj.mes`. A filter outside the implemented set is
  reported as unsupported instead of being approximated.
- ExEdit2 scripts, Scene and NativeCanvas animations, and animations after a
  GPU effect stay placeholders.

## [0.8.3] - 2026-12-07

### Added
- Object midpoints now divide existing effect and audio-plugin keyframe tracks
  across numeric linear and stepped segments. Other curves keep their original
  timing, and manually placed or edited keyframes remain independent.
- The merged workspace stays usable at 480 × 500 logical pixels: a Panels menu
  switches between the media library and the object list, and the media library
  keeps its search, source ranges, and insert actions inside its width.
- Object settings gain a Back to Timeline action and an F6 shortcut that finishes
  the caption being edited before the timeline takes the keyboard. Project, Scene,
  and Layer Settings keep Apply and Cancel in reach while the form scrolls.
- Object parameter names and units get their own column, the animation mode is
  shown apart from the value fields, and the ending value appears when it can be
  edited.
- The export window shows the percentage, processed frames, and estimated time
  remaining together, and keeps its cancel confirmation available while a job
  runs.

### Changed
- Release builds use thin LTO with a single codegen unit, and the macOS bundle
  ships stripped: the application is 29% smaller and its zip 10% smaller.
- The pinned FFmpeg build covers only the encoders the editor uses, and reuses an
  install tree while its build signature is unchanged.
- Development builds keep line tables for this workspace and drop dependency debug
  information, roughly halving a clean debug tree.
- The Rust toolchain is pinned to the 1.100 release line instead of 1.100.0, so a
  patch release is picked up without editing the file.
- Timeline selection and drag feedback show where an allowed move would land and
  mark the source clip while a move is blocked.
- Applying a timeline patch is 34× faster on a 9,000-clip project, a workspace
  edit 2.7× faster, a 3,000-row timeline projection 15× faster, and a preview plan
  refresh 3.5× faster.

### Fixed
- A rejected timeline patch rolls its operations back instead of leaving the
  document half-applied.
- Video and image-sequence exports stop on the first frame with unreadable visual
  content and identify the affected frame and objects. A failed export preserves
  the previous video or removes the incomplete sequence. Batch results list the
  details of each failed item alongside any audio notices.
- The macOS symbol files travel as a separate build artifact, so the release
  page carries the six installable packages and the `SHA256SUMS` list that
  verifies them, and nothing else.

## [0.8.2] - 2026-11-19

### Added
- The portable Linux AppImage is also built for arm64, as
  `Freya-NLE-<version>-linux-arm64.AppImage`. It is produced natively on an arm64
  Ubuntu 22.04 runner rather than cross-compiled, so it links the pinned FFmpeg
  and the same glibc 2.35 floor as the x86_64 image. `BUILD.py --appimage
  --target aarch64-unknown-linux-gnu` builds it locally — the build container
  has to run arm64 natively or through emulation — and the release refuses
  to publish without it
- The release reads each artifact's contents before publishing it: the version,
  commit, architecture, and bundled licence texts come from the payload instead of
  from the file name

### Changed
- The Rust toolchain is pinned to 1.100.0 (`rust-toolchain.toml`, the workspace
  `rust-version`, and every CI job), up from 1.99.1
- Third-party crates in `rust/Cargo.lock` are updated within their compatible
  ranges, resolving 130 packages including `serde_json`, `uuid`, `rustls`,
  `toml`, `icu`, and `zerocopy`. Crates that need a new major version (`slint`,
  `wgpu`/`naga`, `cpal`, `rfd`, `ureq`, and `fontdb`) are left for a separate
  change rather than folded into a patch release

### Fixed
- A note of `99 %` or `101 %` in the audio speed field is now heard. Any speed
  within 1 % of normal was treated as normal and played at 1x, so the two
  nearest settings on AviUtl's percentage control did nothing
- A deeply nested scene can no longer end the process while mixing audio. Scene
  speeds multiply through every enclosing level, and the resulting rate was used
  as a decode length for one frame, so a bad document asked for gigabytes. The
  decode is now bounded, the clip is limited instead, and the log names it once
- An export that could not decode a clip's audio no longer reports an unqualified
  success. The video is still written, and the result names each clip left silent
- The recovery and backup-history windows close on Escape, and their repeated
  per-row buttons announce which snapshot or saved version they act on instead of
  saying "Recover" or "Open" once per row
- The Linux arm64 build compiles. AArch64 passes `va_list` by value, which the
  FFmpeg log bridge did not accept, and two audio-plugin crates spell `c_char` as
  `i8` where AArch64 Linux defines it as `u8`. The crates are patched from
  `vendor/`, and the patch notes say when each can be dropped
- A fractional-frame-rate export keeps its audio clock on the encoder's rational
  rate. The worker mixed at the rounded number the field shows while the encoder
  used `30000/1001`, so the block lengths drifted by a sample and the plugin chain
  treated every frame as a seek
- Stateful audio plugins keep their state when playback is not at 1x. A block took
  its start from the unscaled timeline frame while its length came from the
  scaled rate, so continuity broke on every frame and the chain was rebuilt
- A batch export that writes its video but cannot decode one clip's audio marks the
  item for review and lists every notice in a result panel that scrolls, instead
  of reporting an unqualified success in a clipped message
- Timeline shortcuts no longer fire while a text field has the focus
- Project documents, recovery metadata, backup manifests, effect presets, and
  script-plugin manifests are read through one bounded, regular-file-only path, so
  an oversized file or a FIFO can no longer be loaded in full or block discovery
- An interrupted recovery snapshot whose metadata was discarded keeps the project
  it belongs to, so the recovered project can still resolve its relative media;
  the recovery window can also discard metadata that does not parse
- Nested scene audio is mixed at the child scene's own timebase, and its frame rate
  is converted instead of being assumed equal to the parent's
- The compiled-expression cache evicts old entries without rejecting new ones

## [0.8.1] - 2026-11-13

### Added
- Every release artifact follows one name, `Freya-NLE-<version>-<os>-<arch>`, so
  a download is chosen by platform and architecture instead of by the toolchain
  that produced it. The Arch-compatible archive keeps a `-archlinux` variant
  because it only runs on Arch's current glibc
- A portable Linux AppImage is the standard Linux download. It is built on
  Ubuntu 22.04 against a pinned FFmpeg and carries that FFmpeg, so it does not
  depend on the distribution's copy; it still needs glibc 2.35 or newer, the
  version Ubuntu 22.04 ships
- The macOS Intel bundle exists again. One arm64 runner cross-compiles both
  Apple architectures, so no paid Intel runner is involved
- Each archive carries `build-info.json`, recording the commit, the Rust and
  FFmpeg versions it links, and the minimum system it actually requires
- Each release publishes `SHA256SUMS`, and every archive carries the AGPL text,
  the GPL-2.0 and LGPL-2.1 texts, and the third-party notices it owes its
  recipients

- A log window (Tools → Log) shows the session's recent diagnostics coloured
  by level, filters them, copies them, and saves them for a bug report. Records also go
  to stderr with timestamps, module targets, and `RUST_LOG` filtering (default
  `info`), panics are recorded before the process aborts, and FFmpeg's own log
  output joins the same records instead of writing to stderr directly
- Diagnostics can be written to a rotating `logs/freya-nle.log` under the
  application data directory. The file is off by default; the log window's
  `Write log to file` switch turns it on, and `FREYA_NLE_LOG_DIR` does for
  scripted runs
- A launch that cannot start, for example on a host with no GPU-backed adapter,
  explains why in a native error dialog instead of only on a console that a
  windowed launch does not have

### Changed
- The Rust toolchain is pinned to 1.99.1 (`rust-toolchain.toml`, the workspace
  `rust-version`, and every CI job), up from 1.97.1. Mixing the pinned
  toolchain's compiler with a newer system `cargo` produced builds that failed
  to resolve `proc-macro` crates, so the pin and the toolchain that compiles the
  workspace are now one version everywhere
- The macOS bundle declares the minimum macOS its contents really need.
  `Info.plist` used to promise 12.0 while the bundled Homebrew libraries had
  been built for 15.0, so the application refused to start on the systems it
  claimed to support. Packaging now measures every binary it ships
- Releases link one pinned FFmpeg on every platform instead of whatever the
  build host provided, so the runtime floor is a property of the repository
- The Windows archive carries the Visual C++ runtime it imports, so "portable"
  no longer depends on an installed redistributable. The executable is a
  windowed application with an icon and a version resource instead of a console
  program with neither
- The Linux build no longer links `libfontconfig`, and its archive is a
  `.tar.zst` that preserves the executable bit instead of a zip that did not
- Packaging runs in pinned container images, so a rebuild months later links the
  same glibc and FFmpeg sonames
- A packaging pull request runs the workspace checks once instead of twice:
  `analysis.yml` already calls the same reusable workflow, so `package.yml` only
  keeps its `test` job for the release path. Markdown-only and probe-only pull
  requests skip the 45-minute container, and `rust-checks.yml` pins the same
  `archlinux` digest the packaging jobs build and smoke-test against

### Fixed
- Two versions of one project saved within the same millisecond were ordered
  backwards: the copy saved last was listed as the oldest, so the history limit
  could prune the save that had just been made and the disk-budget sweep
  deleted it first. Versions are now ordered by the stamp and sequence their
  file names encode instead of by the names themselves
- The macOS bundle gained the icon it never had, and registers the project and
  fragment types the application already opens from the command line
- `BUILD.py --arch` no longer requires distrobox: where only podman is
  installed, it runs the build in a container of its own
- Documentation that told readers to run commands that cannot work: the
  `freya-nle-slint` package name in `rust/freya-nle/README.md`, the "open the Lua
  console" step in the plugin examples (there is no console; use Tools -> Log),
  the pre-0.8 artifact names in `CONTRIBUTING.md`, the `.aviqtlfrag` fragment
  format, and a licence table that put winit under MIT and omitted tiny-skia,
  cpal, rfd, libloading, fontdb, and rustybuzz
- The Japanese README said the Qt Quick line was still being pursued in the
  present tense, and both translations were missing the fragments feature and the
  GPU requirement note

### Removed
- Dead code that no build reached: `ApplicationModel::backup_total_bytes`, the
  unused `clip_midpoint_segment_count`/`clip_midpoint_interval` accessors and the
  segment maths behind them, `XcodeBuilder.verify_minimum_system`, an unused
  Slint settings row (`SystemSettingLineRow`), and the duplicated `#[cfg(test)]`
  on `EasingKind::from_abi`
- Files nothing referenced: the `assets/aviutl.svg` placeholder, the `triplets/`
  vcpkg triplet overlays (never selected), and the `.clang-format`/`.clang-tidy`
  configuration left over from the retired C++ frontend
- Application APIs only their own tests reached: the index-addressed backup trio
  (`backup_entries`, `remove_backup`, `open_backup_as_project`, superseded by the
  directory-key API the backup window uses), `save_effect_preset` and
  `save_audio_plugin_preset` (superseded by the `*_scoped` form the preset dialog
  calls), `plan_clip_slip_source_start` (the read half of `preview_slip`),
  `MediaBin::reorder`, and `SelectionProperty::present_objects`; the last two had
  no callback, menu item, or status line, so wiring them meant inventing a
  feature rather than connecting one
- The test-only scaffold that sat in the middle of `bake_plan.rs`: the
  `SceneInput`/`ClipInput`/`EffectInput`/`KeyframeInput` deserialisation model,
  its eight `serde` default helpers, `keyframe_point`, and the four
  `#[cfg(test)]` constructors on `ResolvedTrack`, `CachedEffect`, `CachedClip`,
  and `BakePlan`. They now live in the module's own test block, so production
  `bake_plan.rs` no longer carries a second, silently drifting copy of the
  document schema
- Twelve hand-written temporary-directory helpers across the app, media, and
  export test modules, each rebuilding the same timestamp/pid/sequence name and
  removing the tree only if the assertions passed first. The tests now take a
  `tempfile::TempDir` guard, so a failing assertion no longer leaves files in the
  system temp directory
- Four tests that could not fail: a row projection asserted against a closure
  defined beside it, a `unicode-normalization` behaviour check, a
  `f32_bytes(..).len()` constant, and a compile-time-only `va_list` assertion;
  plus the self-referential default-constants check in `settings.rs` and a
  `StatusMessage::default()` line
- The six GPU compositing tests in `freya-nle-preview`. They required a real
  adapter and were `#[ignore]`d, and no CI job ran them, so the compute-effect
  and MSAA paths they described have been unexecuted since they were written.
  `CONTRIBUTING.md` no longer offers a command for them
- Thirteen of the fourteen no-GPU probe crates. Their conclusion (a GPU-backed
  adapter is required) is already recorded in the probes README and cited from
  five places, and no workflow ever built them. The six shader probes are now one
  `shader-probe` crate with a mode per question, since four of them carried the
  same 28-line shader assembly verbatim; `compositor-cpu-probe` stays as the
  record's other half
- The five `Package` workflow outputs and the steps that wrote them; no workflow,
  release job, or script ever read them
- `vendor/` from `.gitignore` and from `BUILD.py`'s Carla discovery. Nothing wrote
  that directory, so the ignore rule promised a staging area the build did not use
- Five audit records whose subject or conclusion a shipped change replaced
  (the Qt-frontend code audit, the dependency-boundary proposal, the September
  parity burn-down and its polish pass, and the authoritative-run note). What
  each settled is one line in `audits/README.md`, which now indexes the records
  that remain by status
- Three copies of the effect-catalog row projection and three copies of its
  search predicate in `object_settings.rs`, which had already drifted: the two
  menu entries that open the object settings window ran `sync_object_settings`
  alone, so the effect catalog, presets, and palette were stale on open until
  something else refreshed them
- Fifteen copies of the "upgrade this window's weak handle, apply the theme
  index, darken the native chrome" block and fifteen copies of "upgrade, then
  hide" in `lifecycle.rs`. The hide path is now `hide_window`, the theme path a
  small macro (a function cannot work: `ComponentHandle::global` is bound to the
  component type and these are seventeen different generated types), and the
  windows that also refresh translated content keep that work next to the call

## [0.8.0] - 2026-11-09

0.8 is the release the rename lands on: the project is Freya NLE everywhere a
user can see it, the Qt Quick frontend is gone, and the editing surface has
caught up with AviUtl2's everyday capabilities.

### Added
- The workspace layout follows AviUtl2: the chrome, the density, and the
  arrangement of the timeline, preview, and settings panels, so a user coming
  from AviUtl2 finds the controls where they left them
- Scenes are a first-class part of the project. A scene can be labelled and
  filtered, duplicated with its clips and settings, added to an export batch in
  one action, and its frame marks are stored in the document; marks can be set,
  jumped between, and annotated with a note. A duplicate gets its own group ids,
  and a scene output name is checked for duplicates before it can overwrite one
- Objects can be grouped so they select and move together, and the object list
  lists what sits under the playhead, labels and filters rows by kind, opens the
  object menu, and drags a row to change its layer. Layers carry names and
  colours, and the layer settings dialog stores per-layer settings that the
  frame plan applies
- AviUtl text control characters are rendered: `<p>` positioning, `<gh>` line
  spacing, `<tr>` rotation, `<tw>`/`<th>` glyph scaling, ruby annotations over
  their base text, display timing, and the `<s...,outline>` directive for a run's
  own outline width
- Text scripts run with the guarantees the Qt frontend gave them: the scene and
  object context, `mes()` output, and the ability to write the object's
  transform. A text can name a colour from the user's palette via `<$name>`, and
  text presets are applied from `<$name>`
- Emoji are drawn from the application's emoji folder for every still format
  `<&name>` accepts, and advance by the picture's aspect ratio
- Reference expressions are evaluated on parameters, including across layers,
  and a parameter expression can be set from its row menu or edited per
  parameter; expression-driven parameters are marked in the settings list
- Effect presets carry only the parameters the user chose, and a preset can
  store parameter expressions. A preset applies atomically and replays
  keyframe-only expressions, and loading one replaces the keyframe track it
  covers instead of merging into it. Audio-plugin presets follow the same rule
- The colour palette holds several switchable palettes, and a colour can be
  picked from the picker. Effects and objects can copy, cut, and paste from the
  keyboard and from the object menu, and a new effect or object starts from
  saved creation defaults that an object type stores as its input and output
- Project versions are kept as a history: saved versions are configurable and
  can be added manually, the backup folder is configurable, the backup history
  is browsable across projects and can be cleared in one action, and the whole
  backup store is bounded by size
- Several exports can be queued in a batch
- The release checklist documents that every bundled package under
  `effect-packages/` must declare a `min_app_version` no newer than the version
  being released

### Changed
- The Linux and Windows builds package the executable as `freya-nle` and
  `freya-nle.exe`, matching the macOS bundle and the archive names. They were
  still writing `AviQtl`/`AviQtl.exe` into `Freya-NLE-*` archives after the
  rename
- User-facing package-manager text says Freya NLE instead of AviQtl, including
  the translated self-update status line and the message shown when a package
  needs a newer application
- The default package repository is named Freya NLE and points at this
  repository. Old links redirect, so existing installations keep working

### Fixed
- The aspect unit no longer stretches every object to 101× its width
- A damaged project file cannot reach the compositor with infinities, a damaged
  recovery snapshot reports what it is instead of misbehaving, and a hand-edited
  settings file cannot produce unrepresentable values. A project document over
  256 MiB is refused before it is read
- Imported media starts from the saved creation defaults, and imported
  object-file groups map onto native groups
- The missing-media scan resolves against the directory it is given, and saving
  a project stores project-internal media as a project-relative path
- The backup folder field stays in step with Browse and Reload
- An export dialog no longer stretches its audio pickers, and a dialog is
  checked to still fit when the window grows
- Scoped presets accept keyframe-only parameters, and an unselected audio track
  survives a preset replacement
- Justification offsets stay local to each segment, trailing spaces are excluded
  from justification gaps, and authoritative text runs are justified between
  their word gaps. An emoji after a space counts as content
- The text-script sandbox keeps its standard libraries isolated from each other
  and is hardened against shadow removal and loader collection

## [0.7.0-rc.2] - 2026-10-30

### Added
- The batch 4 editing model now has its interface. The timeline carries a docked
  **Media Library** with source in/out points, flat groups, search, insert, and
  overwrite; clips show draggable object midpoints; ripple, roll, slide, and slip
  are one-shot tools in the scene strip with a live outline and a slip source-in
  readout; and a multiple selection shows each object property as uniform,
  mixed, or absent. A mixed parameter edit applies to every selected object that
  has it, skips objects that do not, treats locked layers as skipped, and remains
  one undo step. The library's overwrite replaces exactly the covered range,
  splitting a clip that merely overlaps it so the part outside the range
  survives, refuses a locked layer before changing anything, and every bin
  insert honours the stored source range.
- The application takes a project path on the command line, so a file manager, a
  shell, or a `open`/`xdg-open` hand-off lands on the project instead of on an
  empty launcher. `--help` prints the options and `--version` prints the version
  instead of both being rejected as unknown arguments

- Native effect packages can run as compute shaders. A package declares
  `"mode": "compute"` and a `workgroup` tile in its `aviqtl-wgsl-v1` runtime, then
  provides one `@compute @workgroup_size(x, y, 1) fn aviqtl_main` entry point; the
  host binds the layer texture, the parameter block and an `rgba8unorm` output
  storage texture and dispatches one pass per effect. `"dispatch": n` (1–8)
  chains the shader over its own output with `aviqtl_pass()` for separable
  effects, and `aviqtl_texel(uv)` samples through the host's filtered sampler
  while `aviqtl_original_texel(uv)` reads the layer before the effect chain ran
  and `aviqtl_background_texel(uv)` reads the composition of the layers below.
  Effect passes now record just before their layer is composited, so the
  background input is the current accumulation rather than an empty target.
  Installation rejects a tile that does not match the shader, and the package
  README documents the helpers. Binding an arbitrary named layer remains open
- AviUtl-style expression parameters work again. A parameter stored as a string
  beginning with `=` is evaluated as Lua for each frame with `time`, `index`, and
  the keyframe `value` in scope, in the preview, the export, and the audio plan
  alike. A broken expression keeps the keyframe value instead of zeroing the
  parameter
- macOS exports can use the Apple VideoToolbox encoders (`h264_videotoolbox`,
  `hevc_videotoolbox`) when the linked FFmpeg provides them. A hardware encoder
  that cannot open still falls back to `libx264`/`libx265`/`libaom-av1`, so the
  export completes either way
- Lua plugins keep the conveniences they had under the Qt frontend: LuaJIT's
  signed `bit` library (`tobit`, `bswap`, and `tohex` included), the flat
  `aviqtl_*` function spellings next to the `aviqtl.*` tables, and `print`
- Saving a project stores media that lives inside the project directory as a
  project-relative path, so a project and its footage move together. Loading a
  project or recovery snapshot refuses documents over 256 MiB before reading
  them, matching the bound the Qt frontend applied

### Changed
- The project is called Freya NLE. Crate names, the binary, the macOS bundle
  identifier, the user data directory, and the window titles follow the new
  name. Everything a user already has
  keeps working: an existing data directory and portable settings file are
  carried over on first launch, `.aviqtl` projects and `.aviqtlfrag` fragments
  still open, and scripts written against the `aviqtl` Lua table still run
  because that name is still installed next to `freya`
- Projects are saved as `.freya` and fragments as `.freyafrag`, and the
  fragment format marker is now `freya.fragment`. A fragment saved before the
  rename is rewritten in the current format the next time it is saved
- The icon and splash screen carry the new name. The filmstrip, the chamfered
  plate and the pixel spark are kept from the old mark, the plus sign is now an
  **F** because "Plus" no longer describes the project, and the palette is a
  light blue (`#8AD2F2`) instead of green. The wordmark is set in Space Grotesk
  at a 7.5° oblique and is outlined, so no font is needed to render it

### Removed
- The Qt Quick frontend is gone. `ui/`, `core/`, `engine/`, `scripting/`, the
  Qt test suite, `CMakeLists.txt`, `check.py`, and the Qt CI job left in one
  change, so `python3 BUILD.py` no longer takes `--frontend` or `--qt-dir` and
  there is no CMake build to configure. Everything the Slint frontend read from
  those directories now lives in workspace-owned paths: the 61 built-in effect
  and object definitions are in `catalog/`, the icon font is in `assets/`, and
  the effect-name translations are in `i18n/effect-metadata.json`. QML
  effect and object packages were already rejected at installation; the QML
  example packages and the Qt Linguist `.ts` sources went with the frontend
- The C ABI is gone. The Qt frontend was its only consumer, so all 141 exports were
  retired module by module: the `policy` surface (media timing, permission tables,
  package and recovery validation), the `script`, `preset`, `recovery` and `project`
  document parsers, the easing entry points, the timeline bake and edit helpers, the
  timeline state handle, the timeline domain rules, export, audio and bake-plan
  planning, the keyframe-document and numeric-keyframe evaluators, the plugin and
  package document dispatchers, the settings, permission and package state handles,
  and the effect, script-plugin and package catalog registries that existed only for
  Qt. `rust_core_abi.hpp`, `tests/check_rust_abi.py`, its contract test, the CI step
  and the `staticlib` crate type left with them. The pure-Rust functions behind the
  wrappers still back the app and the tests, and the plain data they shared now lives
  in `freya-nle-core`'s `types` module with Rust names instead of the old fixed-layout
  `AviQtl*` structs

### Fixed
- A macOS release no longer fails at the archive step: packaging writes
  `Freya NLE.app` and archiving now publishes the same bundle instead of looking
  for the pre-rename `AviQtl.app`
- An effect that exists in the catalog but has no preview renderer, and a clip
  whose object type is not in the loaded catalog, are reported once in the
  preview log instead of being dropped without a word, so a broken or
  half-installed package is visible
- Justified text is justified: `Text.AlignJustify` distributes the leftover
  width over the word gaps of every line except the last one instead of drawing
  the paragraph left-aligned
- The object-settings validation errors for integers, numbers, and non-text
  controls follow the interface language instead of always speaking Japanese
- The application calls itself Freya NLE in the `--version` output, the usage
  text, the missing-GPU message, the error-dialog title, the update notice, and
  the About window, which now opens the project page it displays instead of the
  upstream Qt project's page
- An object whose `transform` effect omits a parameter - `scale`, `opacity`, a
  rotation - keeps AviUtl's value for it instead of falling to zero. A transform
  that carried only its offsets used to draw the object at scale 0, so a project
  made only of shapes and generated objects previewed and exported a flat frame,
  and an export looked broken until some video or image happened to fill the frame
- The menu bar belongs to the focused window, so the timeline window now declares
  the same File/Edit/Settings/View/Tools bar as the preview window. Previously the
  menus disappeared while the timeline was key, which is exactly when the editor is
  being used. Every item runs the command the preview window already owns, the
  accelerators step aside while a popup holds a text field, and the project items
  grey out with the same conditions on both windows
- The status line speaks the interface language. A status is one sentence in
  English, Simplified Chinese, and Japanese, composed next to the command that
  produces it instead of in the window that shows it, so `Ready`, `Edit applied`,
  the split refusal, and 71 further sentences no longer appear in English inside
  a translated interface. Text that comes from elsewhere, such as an error from the
  core, is still reported unchanged
- A newly inserted text object starts with contents in the interface language
  instead of AviUtl's Japanese `テキスト`; the object metadata keeps AviUtl's
  default, which a script insert and a project opened from AviUtl still use
- A recovery snapshot that stops being written is reported in the status bar once
  per distinct failure instead of only in a window that is not on screen while a
  project is open. The warning is also withdrawn once the snapshot is written
  again, and it is compared by the whole failure list, so a changed second failure
  is not mistaken for a repeat
- The menu bar's accelerators stay out of the way on the timeline while the zoom
  box or one of the layer dialogs holds the keyboard, so Ctrl/Cmd+Z edits that
  field instead of undoing the project
- A layout command from the timeline menu acts on the timeline's screen, so
  "Bring editor windows onto this screen" no longer pulls the editor to the
  preview window's monitor when the two are on different displays
- Window layouts are applied in physical pixels computed from one monitor's
  scale, so a window that lands on a display with a different scaling factor
  keeps the size and place the layout gave it instead of being doubled or halved.
  A saved layout is captured in that same scale, so restoring it on another
  display keeps its proportions too
- The timeline refuses to split a selection it cannot split with a translated
  sentence rather than an English one

## [0.7.0-rc.1] - 2026-10-22

### Added
- The default application is the Rust + Slint + wgpu frontend. Nine workspace
  crates own application commands, project and timeline state, persistence and
  recovery, preview, rendering, export, audio, Carla hosting, media, and desktop
  presentation, and `BUILD.py` builds and packages it for Linux, macOS, and
  Windows MSVC
- Native WGSL effect and object packages are the extension contract for this
  frontend: shader resources are validated before use, one pipeline is kept
  across frames, and the bundled weather objects and color tint effect are
  written against it and installed through the package manager
- Object midpoints, a media bin, multi-object property editing that reports each
  property as uniform, mixed, or absent, and the ripple, roll, slide, and slip
  trim tools of the batch 4 editing model
- A block of clips can be saved as a fragment (`.aviqtlfrag`) and inserted into
  another scene or project; the format keeps every clip, effect, and parameter
  exactly as this build stores them, so nothing is translated or dropped, and an
  insert that would land on existing objects moves forward instead of overlapping
- AviUtl ExEdit object files (`.exo`) can be imported into the current scene,
  dropped onto the timeline at the pointer, or used to start a new project whose
  settings come from the file. They are read only: writing one would have to drop
  whatever AviUtl cannot express, so fragments are the way work is saved
- The import covers text, image, video, audio, the drawing/transform filter, the
  built-in figure types, and the built-in effects whose parameter meanings are
  confirmed
- Object files are decoded in the code page they were written in, so a file from
  a Chinese pack and one from stock Japanese ExEdit both read correctly
- An import reports what it translated and what it preserved, and a preserved
  script-backed effect names the script it needs
- Importing an object file that would land on occupied frames moves the whole
  block forward and reports it, instead of leaving two objects sharing a layer
  and a frame
- Unmapped ExEdit objects and filters are imported as disabled placeholders that
  keep their names, script parameters, track values, and binary data
- A scene holds up to 512 timeline layers
- Timeline and clip context menus carry a searchable object, effect, and
  audio-plugin catalog, effects have favorites and recent selections, shortcuts
  can be recorded with conflicting bindings rejected, and workspace layouts are
  saved and restored to a position that is on screen
- Text previews while it is edited, a numeric parameter can be scrubbed
  reversibly with one undo step per drag, snapping and fit navigation are exposed
  in the timeline, the launcher lists recent projects, scene boundaries are drawn
  as grid lines, and audio monitoring shows waveform feedback
- Startup lists the graphics adapters it found and refuses a CPU-only adapter with
  an explanation instead of crashing; the standalone `no-gpu-probes` crates used
  for those measurements were later retired after the decision was recorded
- `--validate-gpu` renders a fixed number of frames, reports which backend ran,
  and fails on a recorded wgpu error, so a packaged build can be smoke tested
  without a person at the keyboard

### Changed
- Qt/C++ and QML become an optional behavior reference. `python3 BUILD.py
  --frontend qt` still builds it and it still consumes the shared Rust C ABI, but
  it is no longer compiled into, or shipped with, the application
- Clipboard, duplicate, split, trim, and layer operations preview and commit
  through the same Rust planner, so a drag cannot show geometry the commit will
  not apply
- A continuous parameter edit is one undo step, Ctrl/Command-click selects a
  layer's contents instead of a single clip, and menus, effect selection, and
  window layouts gained the controls recorded in the parity gate
- Lua plugins run on a sandboxed Lua 5.1 VM instead of LuaJIT, and `load`,
  `loadstring`, `loadfile`, `dofile`, `print`, `require`, `module`, `io`, `os`,
  `debug`, `package`, and `ffi` are removed from the plugin globals, so a plugin
  that used LuaJIT extensions has to be adapted
- The Windows MSVC jobs key the vcpkg binary cache on a fingerprint of the tools
  that feed vcpkg's ABI hash, and key the Rust caches on `Cargo.lock` and
  `rust-toolchain.toml`, so a runner image update repopulates them instead of
  rebuilding FFmpeg on every run

### Fixed
- Project saves publish through a unique synchronized temporary file, so an
  interrupted write cannot leave a half-written project where a complete one was
- Effect metadata, shader sources, and native package metadata are bounded before
  they are read, and extracted archive entries are rejected when their names or
  paths would escape the destination
- Preview rendering keeps frame results and decode resources bounded and releases
  inactive decoders instead of accumulating them
- The live parameter preview refreshes the parameter under the pointer instead of
  the first numeric parameter in the stack, and repainting a control no longer
  cancels the binding that a later undo or preset load has to reach
- Overlays take focus and answer Escape, and the save confirmation answers Return
  as Qt's dialog does; a right press on a trim handle still opens the clip menu
- Refused commands, completed edits, and the result of an audio-plugin scan are
  visible in the status bar instead of being projected into no element
- Ruler ticks follow the zoom level, a layer header toggles visibility on a left
  click, and context menus keep the Qt category order and localized names
- Export clamps its range to the timeline duration instead of planning past it
- Bundled MOD examples pass the permission checks they declare, and a background
  audio, discovery, or package worker that disconnects no longer stalls the UI
- The macOS bundle writes a numeric `CFBundleShortVersionString` and
  `CFBundleVersion`, so a candidate tag cannot put an invalid version into
  `Info.plist`

### Removed
- QML extension packages are rejected by the package validator; the native WGSL
  package contract replaces them
- The Slint-only timeline toolbar strip and the hint line under the scene tabs,
  which had no Qt equivalent, so the ruler now sits directly below the tabs
- Duplicated native policy paths, unused Qt restoration helpers, and test-only
  wrappers over business state

## [0.6.2] - 2026-09-05

### Added
- Rust-owned scene bake plans, export and audio planning, runtime settings,
  plugin permissions, package, effect, and script-plugin catalogs, and recovery
  metadata
- Automated Rust C ABI consistency checks and focused coverage for the new
  authoritative core states

### Changed
- Rust timeline state is now authoritative for scene, clip, effect, keyframe,
  and audio-plugin edits, including undo and redo transaction replay
- Qt timeline objects and the native ECS are maintained as projections of the
  committed Rust state instead of independent business-state owners
- Keyframe evaluation, package catalog queries, audio playback, waveform
  generation, video caching, and composite rendering reuse cached or batched data
- Obsolete migration interfaces and duplicated native policy paths were removed

### Fixed
- Preview and exported video frames render deployed objects correctly after the
  transform-pipeline optimization, including objects added after window creation
- Untrusted project, package, plugin, recovery, and shader inputs are bounded and
  validated before reaching native resources
- Recovery generations, package deployment rollback, timeline projection rollback,
  and cross-thread audio/video state updates preserve atomicity and ownership
- Export now rejects invalid image-sequence and audio-planning states instead of
  silently producing incomplete output
- Localized playback-mode values and new package/export errors are normalized and
  translated consistently
- macOS release archives identify the architecture they actually contain and
  verify the packaged app signature before archiving

## [0.6.1] - 2026-08-19

### Changed
- Timeline scene, clip, effect, keyframe, and audio-plugin edits now use
  targeted, reversible Rust state transactions
- Qt timeline objects are reconciled from the committed Rust state after each
  transaction, keeping the native projection aligned with the core
- Optional weather objects are externalized from the main effect packages

### Fixed
- A failed Qt projection synchronization now rolls back both the Rust
  transaction and native timeline mutation atomically
- Scene removal undo restores the original scene position, and batch clip
  geometry edits reject partial application
- Audio duration changes and effect/keyframe updates consistently use the
  committed Rust timeline state

## [0.6.0] - 2026-08-16

### Added
- Portable Rust core workspace with a stable C ABI for project documents,
  settings, presets, packages, effects, scripts, plugins, and keyframes
- Rust timeline planning and baking for editing, selection, snapping, layer
  operations, duration constraints, ID allocation, render data, and audio data
- Rust audio DSP for resampling, mixing, metering, and batch-mix policy
- Reproducible native MSVC builds with committed vcpkg manifests and triplets,
  complete runtime deployment, and dedicated Windows CI coverage
- Opt-in representative video and audio performance workloads with repeatable
  startup, seek, waveform, cache, and memory diagnostics
- Audio plugin scan coverage for large directories, repeated scans, and
  malformed discovery output
- Observable bounded-cache statistics for streaming audio decoding and waveform
  generation
- Visible snap-frame feedback for timeline moves, trims, and media drops

### Changed
- Platform-neutral domain rules now live in the Rust core, while Qt/C++ remains
  responsible for UI, native integration, and framework object lifetimes
- The Windows release artifact is now built with MSVC instead of MSYS2/UCRT64
- Rust is pinned to version 1.97.1 with edition 2024 across local and CI builds
- Windows QML composition capture tests use the OpenGL RHI backend for
  repeatable headless frame capture and encoded-video verification
- Audio decoder test media is generated in buffered blocks, keeping longer
  workload fixtures inexpensive
- Removed the incomplete transition catalog, package type, examples, and
  placeholder assets until transitions are implemented in the real timeline
  and frame-driven composition pipeline

### Fixed
- MSVC packages now include the required Qt, FFmpeg, LuaJIT, Vulkan, and Carla
  runtime libraries without bundling host-only vcpkg tools
- Windows CTest entries now configure their Qt, vcpkg, and Carla runtime paths
  independently of the invoking shell environment
- Relative audio plugin search paths now scan the resolved application-relative
  directory instead of the process working directory
- Main-window split commands now apply to the complete clip selection
- Video encoding now queries supported pixel and sample formats through the
  API required by FFmpeg 8 and libavcodec 63

## [0.5.8] - 2026-07-23

### Added
- Green release baseline checks for canonical versioning and tag consistency
- Independent autosave snapshots and startup crash recovery for multiple
  projects
- Recovery coverage for formal saves, discarded projects, corrupt snapshots,
  stale data, and orphaned snapshot cleanup

### Changed
- Local and manually dispatched builds now use the canonical CMake project
  version instead of reporting `0.0.0`
- Tagged release builds reject tags that do not match the project version
- Qt Test output is explicitly routed through CTest on all platforms
- Periodic recovery serialization and disk writes now run outside the UI thread
- Project-level resolution, frame-rate, and sample-rate changes now mark the
  project as unsaved

### Fixed
- Preset path containment checks now handle Windows path separators correctly

## [0.5.7] - 2026-07-22

### Added
- Unified, searchable object and effect catalog with package provenance
- Daily editing reliability coverage for project editing workflows

### Fixed
- macOS QML composite test asset deployment

## [0.5.6] - 2026-07-19

### Added
- Large-timeline performance and QML viewport virtualization fixtures
- Encoded QML export, shader rendering, and video decoder round-trip coverage
- Observable GOP and bounded frame-cache eviction coverage

### Changed
- Continuous timeline zoom now reuses the loaded viewport range
- Test suite labels and coverage were streamlined

## [0.5.5] - 2026-07-13

### Added
- Animated text and real `CompositeView` capture tests

### Changed
- Removed dead code and hardened package quality checks

## [0.5.4] - 2026-07-12

### Added
- Atomic project saves and missing-media recovery workflow
- Hardened timeline batch movement and export output integrity

### Fixed
- Linux headless test startup and rendering/audio correctness issues

## [0.5.3] - 2026-07-08

### Added
- AviUtl operability and timeline edit-target specifications
- Daily editing workflow coverage and catalog provenance metadata

### Changed
- Export failures now identify configuration, capture, and encoding stages
- Windows and macOS release packages were reduced in size

## [0.5.2] - 2026-07-05

### Added
- Timeline skimmer edit target
- Chunked audio decoding and waveform peaks

### Changed
- Security, correctness, memory, and thread-safety hardening

## [0.5.1] - 2026-06-30

### Fixed
- macOS CI test failures

## [0.5.0] - 2026-06-30

### Added
- Installable effect packages and expanded plugin examples
- Advanced package management and effect registry/package tests
- Undoable audio plugin changes and configurable undo history
- Dissolve, Push, Zoom, and Wipe transitions
- CONTRIBUTING.md and CHANGELOG.md
- macOS and Windows test steps in the release workflow

### Fixed
- Wipe compositing between previous and next scenes
- Push transition reverse-direction positioning

### Removed
- Duplicate packaged transitions in favor of built-in transitions
- Empty plugin placeholder directory

## [0.4.0] - 2026-06-24

### Added
- GPU compute shader effects (SRB pre-allocation, dirty flags, separable blur, bitonic sort)
- Encoder discovery with preset/profile selection
- BorderBlur O(n²) → O(2n) optimization with edge-detect blend
- Multi-pass ping-pong correctness for 3+ pass dispatches

### Fixed
- macOS packaging: Carla-discovery-native Homebrew RPATH

## [0.3.2] - 2026-06-22

### Fixed
- macOS build: replace std::atomic<shared_ptr> with mutex-protected shared_ptr

## [0.3.0] - 2026-06-19

### Added
- Lua plugin system with permissions, scripting engine, and package manager
- Audio mixer with plugin persistence and workspace UI
- Effects for video objects
- Keyframe evaluation and media utility refactoring
- Unit tests for KeyframeUtils and MediaUtils

### Fixed
- Plugin startup parameter handling

## [0.2.0] - 2026-06-15

### Added
- Compute shader effects and effect presets
- ECS refactoring (removed CoreBridge singleton)
- Centralized media duration calculation
- libx264 fallback codec for video export

### Changed
- Project renamed to AviQtl-Plus
- New icons and splash screen

## [0.1.3] - 2026-06-12

### Added
- Audio-video linking and playback speed handling

## [0.1.0] - 2026-06-08

### Added
- Initial release
- Timeline editing with clips, effects, transitions
- Video/audio export with FFmpeg
- Cross-platform builds (Linux, Windows, macOS)
- CI/CD with automated releases
