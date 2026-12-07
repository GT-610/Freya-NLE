# 代码效率与构建体积审计

> 状态：Active input。2026-12-07 全仓静态审计，**未修改任何源码**。
> 本文的每一项都标注了「实测」或「估算」。实测数字来自现有产物与 `rust/target` 的
> 实际统计；估算数字在实施前必须复测。

## 这次审计settle了什么

三条结论：

1. **体积的大头完全不在依赖里。** 48.6 MB 的二进制中 17.9 MB 是符号表——项目
   `[profile.release]` 只有 `panic = "abort"` 一行，没有 `strip`、没有 `lto`、
   没有 `codegen-units`。17 个包 701 个锁文件条目里只有 139 个真的进了二进制。
   去翻依赖是找错方向。
2. **运行时的开销是乘法，不是加法。** 一次编辑要付四遍代价：整个
   `ProjectDocument` 深拷贝两次 → 三个 `PreviewPlanner` 各自把**所有场景**的
   bake plan 重建一遍 → UI 每个 clip 行重新分配子 model（于是每行都判为
   changed）→ 帧路径没有 raster cache，文本每帧重新 shaping。任何单独修一处都
   会被另外三处掩盖。
3. **没有基准，就没有下一步。** 全仓没有 criterion/divan，没有任何计时埋点，
   CI 也没有性能门禁。批次 3 以后的改动在没有测量之前无法判断是快是慢。

## 实测基线

| 项目 | 数值 | 来源 |
| --- | --- | --- |
| 发布二进制 | 48,596,608 B (48.60 MB) | `build/Freya NLE.app/Contents/MacOS/freya-nle` |
| `__TEXT` | 29,229,056 B | `otool -l` |
| `__LINKEDIT` | 17,909,376 B（占二进制 36.9%） | `otool -l` |
| 符号数 | 85,448（DWARF 段为 0，`__LINKEDIT` 的 98.7% 是 nlist+strtab） | `nm -a`、`dwarfdump --statistics` |
| 5 个 FFmpeg dylib 合计 | 19,278,096 B（libavcodec 14.6 MB） | `Contents/Frameworks` |
| 整个 bundle | 68,233,859 B (65.07 MiB) | `find -exec stat` |
| `Contents/Resources` | 588 KiB（占 0.9%） | `du` |
| macOS zip / Linux AppImage | 23 MB / 30 MB | `dist/` |
| `rust/target` | 131 GB（`debug/deps` 83 GB、`debug/build` 41 GB） | `du` |
| 二进制内实际编译的 crate | 139 / 701 | 从 `strings` 的 registry 路径提取 |
| 全仓 `.clone()` | 1,193 处（`freya-nle` 463、`freya-nle-app` 373、`core` 239） | grep |
| 全仓 `format!/to_string/to_owned` | 1,895 处 | grep |

**实测：只加 `strip`。** 拷贝现有二进制执行 `strip`，48,596,608 → 31,403,136 B，
即 **−17.19 MB（−35.4%）**。这是全仓性价比最高的一行改动，且不需要重新编译。

---

## 批次 0 — 立即可做（零风险，含已实测收益）

| # | 动作 | 位置 | 收益 | 风险 |
| --- | --- | --- | --- | --- |
| 0.1 | `strip = "symbols"` 加进 release profile | `rust/Cargo.toml:27` | **实测 −17.19 MB**（二进制 −35.4%），bundle 68.2→50.8 MB，zip 推定 ~23→~17 MB | 无。但必须同时归档未 strip 的二进制或 `split-debuginfo = "unpacked"`，否则崩溃栈没有符号。**不要用 RUSTFLAGS 实现**——会覆盖 `.cargo/config.toml` 里的 `-headerpad_max_install_names`，导致 macOS 打包的 `install_name_tool` 失败（`BUILD.py:1915` 已经踩过并留了注释） |
| 0.2 | 打包拷贝时过滤 `.DS_Store` | `BUILD.py:334` `copytree(...)` 无 `ignore=` | 12.3 KB；清洁性 > 体积。`.gitignore` 已忽略但工作区里仍存在，所以真的被打进用户包了 | 无 |
| 0.3 | 删除未使用的 dev-dependency `pollster` | `freya-nle-preview/Cargo.toml:16` | 该 crate 的 `pollster` 引用数为 0 | 无 |
| 0.4 | 统一 lint 策略到 `[workspace.lints]` | `rust/Cargo.toml`；`freya-nle/Cargo.toml` 目前是唯一没有 `[lints]` 的 crate | 最大的、改动最频繁的 crate 反而没有 `unsafe_code` 约束；`freya-nle-carla`/`freya-nle-core` 只设了 `unsafe_op_in_unsafe_fn` | 无。`freya-nle-media` 需要在自身表里覆盖成 `deny`（已有注释说明原因） |
| 0.5 | 回收 `rust/target` 死空间 | `rust/target/debug/{build,deps,examples}` + 孤儿二进制 `aviqtl-slint`/`aviqtl-egui`/`probe` + `libaviqtl_*` | **约 125 GB**。83 GB 的 `deps` 里有 ~50 GiB 是被取代的 rlib（`objc2_app_kit` 最多 80 份、`naga` 132 份、`freya_nle_core` 204 份）。`.build_tmp/ffmpeg/**` 在 `target` 之外，不受影响 | 无。不删的话 `cargo` 每次都要 stat 这些目录，备份和 Spotlight 也会慢 |
| 0.6 | `build.rs` 增加 `rerun-if-changed=translations` | `rust/freya-nle/build.rs` | `slint-build` 会为 `.slint`/图片/字体发 rerun 指令，但 `.po` 译文是否在其中没有确认；改译文可能不触发重编译 | 无 |

---

## 批次 1 — 构建配置（低风险，收益确定）

这一批改的是「怎么编」，不碰业务代码。

| # | 动作 | 位置 | 收益 | 风险 |
| --- | --- | --- | --- | --- |
| 1.1 | `lto = "thin"` + `codegen-units = 1` | `rust/Cargo.toml:27` | **估算 −2.0~3.5 MB**（`__text` 现为 23.5 MB）。`codegen-units=1` 单独就能拿到大部分收益且更便宜 | 低-中。`lto="fat"` 会多花 3~8 分钟 CI 并可能暴露跨 crate 符号问题。同时是运行时性能的乘数——所有 clone 密集路径都会受益 |
| 1.2 | `[profile.dev] debug = 1`（`line-tables-only`）+ `[profile.dev.package."*"] debug = false` | `rust/Cargo.toml:24` | debug 产物直接减半。现在单个 `libnaga.rlib` 就有 35–42 MB，`target/debug/freya-nle` 214 MB（其中 2/3 是调试元数据） | 低。这是阻止 target 再次长回 131 GB 的根本手段。**已由并行的构建体积任务落地**（`rust/Cargo.toml`、`tools/ui-snapshot/Cargo.toml`），不要重复派活 |
| 1.3 | 为本机开发重新开启增量编译 | `[profile.dev] incremental = true` | `~/.cargo/config.toml`（用户级，不在仓库里）写着 `incremental = false`，注解是「.rcgu.o 曾堆积 166GB」。实测 `target/debug/incremental` = 0 B。结果：改 `workspace.rs` 一行要全量重编 app + bin | 低。但必须先做 1.2，并且要给 `.o` 增长设一个观测手段——166 GB 那次是症状，不是理由 |
| 1.4 | 把 `FFMPEG_DIR` 固定进 `.cargo/config.toml` 的 `[env]` | `.cargo/config.toml` | 实测有 57 次真正执行的 `ffmpeg-sys-the-third` bindgen。`ffmpeg-sys-the-third/build.rs:695` 会 `rerun-if-env-changed=FFMPEG_DIR`，而 BUILD.py 指向 `.build_tmp/ffmpeg/<triple>`、手动 `cargo build` 指向 Homebrew，两者交替就废掉 ffmpeg→media→render→preview→export→app→bin 整条链 | 低。用 BUILD.py 已经在用的那个值即可 |
| 1.5 | `RUSTC_WRAPPER=sccache` | `BUILD.py:269` `cargo_environment()` + CI | `rust/target` 和 `.build_tmp` 是两棵独立的依赖树，同一台机器上同一套 428 个包要编两遍；macOS 两个架构又是两遍 | 低 |
| 1.6 | CI 给 PR 门禁加 `actions/cache` | `.github/workflows/rust-checks.yml` | 现在**完全没有缓存步骤**，`CARGO_BUILD_JOBS: 2`、`timeout-minutes: 45`，而且 clippy 和 test 各是一次冷编译。`msvc.yml:172-187` 已有正确写法可抄 | 低 |
| 1.7 | 去掉 `--all-features` | `rust-checks.yml:55-56` | 9 个成员的 manifest 里**没有一个声明 `[features]`**，所以 `--all-features` 是空操作，但有误导性。真正扩大编译面的是 `--all-targets` 拖进 `i-slint-backend-testing`，它额外带进了一套 `skrifa`/`read-fonts`/`font-types` | 低 |
| 1.8 | macOS 发布拆成矩阵 | `.github/workflows/package.yml:281-291` | 现在 aarch64 和 x86_64 串行、各自冷编，共享 240 分钟预算；Linux 任务已经是逐架构矩阵 | 低 |
| 1.9 | 归档未 strip 的二进制 / dSYM | `BUILD.py` 打包段 | 配合 0.1，保留崩溃符号化能力 | 低 |

---

## 批次 2 — 体积第二阶段：FFmpeg（占 bundle 28%）

FFmpeg 是仅次于符号表的第二块，19.28 MB。当前 `scripts/build-ffmpeg.sh:266-277` 没有任何
`--disable-everything`，也没有逐编解码器收敛——`indeo3`、`rpza`、`8bps`、`cook`、`mace3`、
`ralf`、`vmdvideo`、`dyacinvideo` 这些早已无人使用的编解码器全在包里。

| # | 动作 | 收益（估算） | 风险 |
| --- | --- | --- | --- |
| 2.1 | `--disable-encoders` + 显式 `--enable-encoder=` | −2.0~3.0 MB | **低**。UI 只提供 16 个视频 + 5 个音频编码器名（`freya-nle-media/src/encoder.rs:19-37`），而且是运行时 `find_by_name` 探测，缺了就从界面消失（`encoder.rs:115-133`），不会崩 |
| 2.2 | `--disable-network` + 收敛 protocol | −0.3~0.5 MB | **低**。`freya-nle-media` 只按路径打开媒体（`lib.rs:180,465`），整个 crate 没有 URL 输入 |
| 2.3 | 收敛 demuxer/muxer/parser/bsf/hwaccel | −1.0~1.5 MB | 中 |
| 2.4 | 全量 `--disable-everything` + 精选 decoder | 再 −4.5~6 MB | **中-高**。解码必须覆盖用户任意媒体，这是唯一不该激进的一项。保留 h264/hevc/av1/vp8/vp9/prores/dnxhd/mpeg2/mpeg4/mjpeg/ffv1/huffyuv/rawvideo + aac/mp3/opus/vorbis/flac/alac/ac3/dts/pcm + png/webp/tiff |
| 2.5 | `--disable-avdevice --disable-avfilter --disable-postproc` | 0 MB 体积，省 CI 分钟 | 无。这三个库本来就不打包（只发 5 个 dylib），只是白编译 |

2.1+2.2 是真正的低风险高收益组合，约 −2.5~3.5 MB，改的是 configure 行，不碰 Rust。

**顺带一提：** `scripts/build-ffmpeg.sh:129-135` 里 `--enable-videotoolbox` 和
`--enable-audiotoolbox` 各出现两次，`--enable-appkit` 不是真实存在的 configure 选项。
不影响体积，只是别让下一个人重新推导一遍。

---

## 批次 3 — 编辑路径（运行时最大收益，必须先测量）

这是「乘法」的第一、二、三层。**在任何改动之前先做 6.1 的基准**，否则无法判断收益。

| # | 问题 | 位置 | 成本模型 | 影响 |
| --- | --- | --- | --- | --- |
| 3.1 | 每次 apply 深拷贝整个 `ProjectDocument`，**两次** | `timeline_state.rs:1076`、`project_io.rs:170` | O(文档字节) × 2 / 每次编辑。`apply_patch` 先 clone 再重放再 `validate_document`（两个 `BTreeSet` + 全量遍历），随后 `refresh()` 又 `snapshot()` 一次，只为让 app 侧能读 `document`。30 MB 工程 = 每次编辑 ~60 MB 分配；60 Hz 拖动 = ~3.6 GB/s 分配器流量。上限 `MAX_PROJECT_DOCUMENT_BYTES` 是 256 MB | **高** |
| 3.2 | bake plan 按 revision 重建**所有场景**，而且有三个独立的 `PreviewPlanner` | `workspace.rs:5663/5671`（bump）→ `playback.rs:139` → `scene.rs:99` → `scene.rs:539` `build_render_plans` → `bake_plan.rs:44` | 一次编辑 = 3 × O(场景数 × clip × effect × track)。`from_document` 对每个场景重新 clone 每个 param map、重解每条 keyframe track、重建 120 帧桶索引。`bake_plan.rs` 里 `dirty`/`incremental` 零命中 | **高** |
| 3.3 | `clip_midpoints()` 在逐 clip 的投影循环里做线性查找并 `.cloned()` | `projection.rs:153` → `workspace.rs:297` → `workspace.rs:3499` `.cloned()` | O(C²) 比较 + C 次整份 clip 深拷贝 + C 个 `VecModel` 分配 / 每次 UI sync。3000 clip = 450 万次比较 + 3000 次文档拷贝 | **高** |
| 3.4 | 选区是 `Vec<i32>`，在遍历全表的循环里 `contains` | `selection.rs:38/42`、`workspace.rs:399` | O(C·S)；3000 clip × 3000 选中 = 900 万次比较 / 每次重建 | **高** |
| 3.5 | `plan_clip_replacements` 每个替换项 `position()` 一次，且 4 次 clip 深拷贝 | `timeline_state.rs:1605/1635` | O(S·N) 扫描 + 4·S 次拷贝。跨 500 对象改一个参数 ≈ 150 万次比较 + 2000 次 clip 拷贝，才走到 `apply_patch` | **高** |
| 3.6 | 改时长要重排每条 keyframe track，且逐个插入 midpoint | `timeline_state.rs:1767` → `keyframe_document.rs:484` → `:431` | O(E·T·M·K log K) + O(E·T) 次 track 拷贝 / 每次 trim。`insert_midpoint_keyframe` 每次都 `resolve_track`（flatten + 两次 sort）+ `track.clone()` | **高** |
| 3.7 | 参数拖动每 tick 的克隆扇出（约 8 次深拷贝 + 3 次全模型重建） | `workspace.rs:2198`、`2825`、`5660`、`lifecycle.rs:917` | 每个 tick，而不是每次提交 | **高** |

修法方向（按 3.1→3.4 的顺序做，前两项收益最大）：

- 3.1：patch 直接 `&mut` 索引到活文档，外层加「失败即回滚」守卫；`refresh()` 改成 move。
- 3.2：`PreviewSourceKey` 的失效粒度从「整个文档 revision」收窄到 `(scene_id, clip_id)` +
  内容哈希；三个 planner 合并成一个，或至少共享一份 `BTreeMap<i32, SceneRenderPlan>`。
- 3.3：midpoints 直接从 `timeline_clips()` 手上已有的那个 `ClipDocument` 读，不要回查。
- 3.4：`HashSet<i32>`（或按 id 的 bitset）判成员，`Vec` 只保留顺序。

---

## 批次 4 — 帧路径（渲染 / 预览 / 导出）

| # | 问题 | 位置 | 成本 | 影响 |
| --- | --- | --- | --- | --- |
| 4.1 | 每个预览请求把整棵场景树**深比较 + 深拷贝** | `decode.rs:492/499` | 每显示帧两次遍历整棵树 + 一份完整堆分配，下一帧就丢。`PreviewScene` 含 `Vec<PreviewSource>`，每个带 owned `String` effect id、`Box<[[f32;4];16]>`、`TextRun` 全集、`Option<Box<PreviewScene>>` 嵌套 | **高** |
| 4.2 | 文本/形状/过程对象**每帧从头栅格化**，没有 raster cache | `decode.rs:788`、`text.rs:85`、`shape.rs:56` | 静态字幕每帧重跑 rustybuzz shaping + glyph 轮廓 + 新建 `Pixmap`。`PreviewSource::render_cache_key()`（`decode.rs:684`）已经算出来了，但只当 GPU layer key 用，从没用来跳过栅格化 | **高** |
| 4.3 | 导出每帧一次阻塞式 GPU 回读 | `export/lib.rs:331`、`surface.rs:158` | `map_async` + `poll(wait_indefinitely)` + `recv()`；且和 UI 预览共用同一个 `Device/Queue`（`main.rs:315-319`），每帧把 GPU 管线冲掉，第 N 帧编码无法和 N+1 合成重叠 | **高**（导出吞吐） |
| 4.4 | `VideoFrame` 是裸 `Vec<u8>`，每帧 2~3 次整帧拷贝 | `media/lib.rs:529/606/596/628` | `#[derive(Clone)]` + `remember_frame` clone + `receive_until` clone + 缓存命中再 clone + `convert()` 里 `vec![0u8; ...]` 逐行拷。1080p ≈ 24 MB 无意义 memset+memcpy/帧，4K ≈ 100 MB | **高** |
| 4.5 | 每个合成图层开一个独立 render pass，各自 load+store 整个 target | `render/lib.rs:2337`（MSAA 见 `:2251`） | 1080p 每个 pass ≈ 16 MB tile 流量；10 层 ≈ 160 MB/帧。而视图、附件、pipeline 类都没变 | 中-高 |
| 4.6 | 每个 complex-blend 图层做一次全分辨率 `copy_texture` | `render/lib.rs:2358`、`:2528` | 3 个 complex 层 @1080p ≈ 50 MB 额外读写/帧 | 中 |
| 4.7 | 音频时钟为了拿音频列表，把**整个视频场景**重建后丢弃 | `playback.rs:336`、`scene.rs:108` | 在 `while queued_frames < target` 循环里，最高 ~8 次/秒的完整 `build_scene`（含嵌套场景递归、逐层 effect 构造）。而且 `AudioPlaybackRuntime` 又持有一份 `PreviewPlanner`，bake plan 在内存里也重复 | 中-高 |
| 4.8 | 逐层 uniform/effect buffer 每帧重新编码并上传，不管变没变 | `render/lib.rs:3156`、`:3496`、`effects.rs:2913` | 4 次堆分配 + 2 次 `write_buffer` / 层 / 帧 | 中 |
| 4.9 | `VisualEffect::encoded()` 以 `match self.clone()` 开头 | `effects.rs:349` | 每个 effect 每帧克隆一个 `String` + 256 字节 `Box`，只为进那个空分支 | 中 |
| 4.10 | emoji 查找每帧、每 emoji 做锁 + `Vec<PathBuf>` clone + 最多 10 次 `stat()` | `text.rs:596` | 在查 `EMOJI_CACHE` **之前**就做了字符串拼接和文件系统探测；而文本本来就每帧栅格化（4.2），两个问题相乘 | 中 |
| 4.11 | 预乘→直通 alpha 转换整帧拷贝 + 每像素 3 次整数除法 | `text.rs:1712`、`shape.rs:307`、`procedural.rs:485` | 1000×300 的文本对象 ≈ 100 万次除法/帧/对象 | 低-中 |
| 4.12 | 图层排序在比较器里算相机投影和三角函数 | `render/lib.rs:1750/1766` | O(n log n) × ~6 次超越函数；20 层 ≈ 1000 次多余 `sin_cos`/帧 | 低-中 |
| 4.13 | 16 ms tick 无条件干活；`label()` 每层每帧分配 | `main.rs:822`、`decode.rs:685` | 空闲时 `AudioPlaybackRuntime::update`、波形更新、8~10 次无条件 Slint 属性写入都在跑；`label()` 生成 `String` 只为一条永远不显示的报错 | 低-中 |

**已经做对的，不要动：** pipeline 与 layout 在 `Compositor::new_with_sample_count`
（`render/lib.rs:1780-2090`）一次性建好，帧循环里不建 pipeline；`CompositionTargets`
只在尺寸变化时重建；`GpuLayer` 用 `FrameStamp` 跳过未变的源上传；`GpuEffectPasses`
按 shader hash 缓存，改 effect 参数不会重编译 WGSL；naga 校验在 catalog 加载时做一次
（`effect_catalog.rs:268`）；解码在独立线程，队列只保留最新请求；图片有按字节预算的 LRU；
字体数据加载一次并从 `face_bytes` 读；告警有去重集合（否则导出会每帧刷一条）。

---

## 批次 5 — UI 层（Slint）

| # | 问题 | 位置 | 成本 | 影响 |
| --- | --- | --- | --- | --- |
| 5.1 | 每次 `sync_windows` 重写每一行，且每行都带**全新的**子 model，所以没有任何一行能比较相等 | `projection.rs:435`、`:142`、`:153` | `set_row_data` 无条件 `row_changed`（Slint 源码 `model.rs:478-482`），`ModelRc` 的相等是**指针相等**（`model.rs:719-729`）。结果是每个 clip delegate 重新求值，它下面的 `for peak` / `for midpoint` delegate 被销毁重建。45 个调用点，其中 `callbacks.rs:3280` 是框选的**每次指针移动** | **高** |
| 5.2 | 时间尺没有虚拟化：最多 2048 个 tick delegate（每个 1~2 个 Rectangle + 1~2 个 Text），每次缩放重建 | `timeline.slint:218`、`:1112`、`:1108` | 项目越长越慢。旁边的网格已经做对了（`:198-208` 按视口裁剪、上限 512），照抄即可 | **高** |
| 5.3 | 图层网格按**最大**层数实例化（默认 128，上限 512）：128 个 `LayerHeaderItem`，每个内嵌 `ContextMenuArea` + `Menu` 带 **12 个 `MenuItem`**，外加 128 个背景矩形和 128 条行线 | `projection.rs:205`、`settings.rs:89`、`timeline.slint:1245`、`timeline-items.slint:138` | 静态构造 ~2.5k 元素 + 1536 个 MenuItem | 中 |
| 5.4 | 标记每次 transport tick 都重建：`format!` 出新的 `SharedString`，然后两个窗口各来一次整表 sweep | `projection.rs:535`、`:450-476` | 播放时每帧；标记同时喂两个窗口的菜单栏 | 中 |
| 5.5 | 波形是**每个音频 clip 96 个兄弟 Rectangle**，而且被 5.1 的 churn 反复重建 | `timeline-items.slint:314`、`playback.rs:679` | 96 × 音频 clip 个元素 | 中 |
| 5.6 | 日志窗整表替换 model、最多 400 个自动换行 Text；300 ms 定时器在窗口隐藏时照跑 | `log_window.rs:111`、`:25`、`:71` | 有其它途径可以复用 `update_vec_model`，导出对话框已经在用 `ListView`（`export.slint:280`） | 中 |
| 5.7 | 播放时 60 Hz 全窗口重绘，而 femtovg 渲染器**没有脏矩形** | `main.rs:624`、`:864` | `main.rs:864` 那句 `request_redraw` 是多余的——playhead 属性变化本身就会请求重绘 | **高**（但修法最简单） |
| 5.8 | 空闲 tick 的无谓工作：设置窗可见时分配 `Vec<bool>` 同步键；波形应用时 O(N) 克隆所有 clip 的 `row_data` | `main.rs:641`、`object_settings.rs:1003`、`playback.rs:759` | 每帧，含空闲 | 中 |
| 5.9 | 长列表全是 `ScrollView` + `for`，从不用 `ListView` | `object-settings.slint:433`、`easing-config.slint:432`、`timeline.slint:2155` | 视口外的 item 不绘制但仍被构造、布局、每次通知都访问 | 中 |
| 5.10 | timecode 在依赖 playhead 的 binding 里格式化 | `timeline.slint:1585`、`transport-bar.slint:50` | 每帧每窗口 ~16 次字符串分配；Rust 已经在 `projection.rs:570` 格式化过 `frame_counter_text` 了 | 低 |

**已经做对的：** 单包编译（`build.rs:17` 一次 `compile_with_config("ui/app.slint")`，
无 `include_modules()`、无 `EmbedForSoftwareRenderer`、无 style selector）；
`animate` 只用在 `background` 上（12 处），从不 `width`/`height`，所以没有逐帧 relayout；
所有弹窗都有 `if` 守卫，不存在隐藏的 overlay 树；滚动/缩放用共享的
`shared-viewport-x/y` 双向绑定，没有尺子和内容的滚动互搏；`update_vec_model`
（`projection.rs:428-450`）本身是增量复用行的，只有日志窗绕过了它；波形构建在后台线程
且可协作取消；**没有任何 Rust→Slint 的反向反馈环**，也没有 binding 直接调用 Rust 回调。

---

## 批次 6 — 结构性改动（需要基准支撑）

| # | 动作 | 说明 |
| --- | --- | --- |
| 6.1 | **先建基准** | 全仓没有 criterion/divan，没有计时埋点，CI 没有性能门禁。建议：`rust/benches` 或独立 `freya-nle-bench` crate，覆盖 (a) 3000 clip 单次编辑 `apply_patch` (b) 一次 `rebuild_with_media_directory` (c) `timeline_clips()` 投影 (d) 1080p 单帧合成 (e) 1 分钟 1080p 导出。没有这五项，批次 3/4 的每一条都无法验证 |
| 6.2 | app 到 render 的「幽灵依赖」 | `freya-nle-app/Cargo.toml:12` 依赖 `freya-nle-render`，但 29,585 行里只有 **2 处**引用（`effect_catalog.rs:4` 和 `:630`）。把这一个 `NativeEffectMode` 挪进 `freya-nle-core`，`cargo check -p freya-nle-app` 就不用编 wgpu-core + naga + wgpu-hal + femtovg |
| 6.3 | `workspace.rs` 拆分 | 10,875 行：1–180 类型，207–5735 一个 `impl WorkspaceModel`（5,528 行，359 个 `pub fn`，无子模块），6278–10875 是 `#[cfg(test)]`（占 42%）。真正的问题不是文件大，而是 `DocumentStore`（文档副本 + 索引 + revision）和 `GestureState`（待提交 patch、脏标记）混在一个 struct 里，导致 3.1/3.2/3.7 只能在 22 个 `.sync()` 和 ~40 个 `execute` 调用点分别修 |
| 6.4 | `freya-nle-core` 拆分 | 24,122 行，是 6 个 crate 的依赖。改一次重编 6/9 个 crate。把 timeline/bake 类型（`timeline_state.rs` 3,886 + `bake_plan.rs` 3,864）与编辑模型分开 |
| 6.5 | 并行化 | 整个 workspace 只有 4 处 `thread::spawn`（recovery、package、audio discovery、测试）。core / render / export / preview **一处都没有**。导出是单核；`bake_plan::evaluate` 取 `&mut self`，阻碍按帧分片。风险：内部可变缓存要按 worker 复制（内存 vs 吞吐的取舍，需要测量） |
| 6.6 | keyframe 求值改二分 | `keyframe_document.rs:262`、`bake_plan.rs:505` 是线性扫描。`ResolvedTrack.points` 本来就有序，`partition_point` + 缓存上一段索引即可。单次 keyframe 编辑现在还要额外跑 ~4 次 `resolve_track`（`workspace.rs:1677` 等 6 处），每次都是两次深拷贝 + 两次排序 |

---

## 已证伪 —— 不要做

这些是我或子代理提出、但被证据否掉的。记在这里，免得下次重新推导。

| 假设 | 结论 | 依据 |
| --- | --- | --- |
| `image` 被两个 crate 声明了不同 feature，所以编译了两份 | **否**。`resolver = "3"` 下 feature 取并集，二进制里只有一个 `image 0.25.10` | `strings` 提取的 139 个 crate 列表 |
| `Cargo.lock` 里的 `rav1e`/`ravif`/`exr`/`qoi` 进了二进制 | **否**。链路是 `ravif → image → i-slint-compiler → slint-macros`，是 proc-macro 的**宿主侧构建依赖**。`nm` 在二进制里查到 0 个符号 | `nm` + `cargo tree -i` |
| Slint 同时编了 femtovg 和 wgpu 两个渲染器 | **否**。`renderer-femtovg-wgpu` 是「用 wgpu 承载 femtovg」，一个渲染器。软件渲染器和 Skia 渲染器都没编进来 | `main.rs:135` `require_wgpu_29`；`deps` 里只有 `i_slint_renderer_femtovg` |
| `compat-1-2` 拖着旧代码，可以去掉 | **否**。它是**空 feature**（`slint-1.17.1/Cargo.toml`），去掉省 0 字节 | 同上 |
| 去掉 `accessibility` 省 0.15 MB | **不建议**。UI 里遍布 `accessible-label:`/`accessible-description:`，还有专门的 `tests/dialog_accessibility.rs` | grep 结果 |
| 把 SVG 图标转成 PNG 就能去掉 `usvg`/`resvg`（0.53 MB） | **否**。`svg` 是 `i-slint-core` 的 `std` feature 的成员，而这个构建必须要有 `std`；从 `slint` 门面关不掉，只能 vendor 一份改过的 `i-slint-core` | `i-slint-core-1.17.1/Cargo.toml:87,100-102` |
| 两套字体栈（~1.9 MB）是重复的 | **否**。`rustybuzz`/`fontdb`/`ttf_parser` 与 `usvg` 共用单实例，真正重复的只有 `skrifa` 和 `read-fonts` 各两个版本（`swash` 落后于 `i-slint-common`），约 0.2–0.3 MB，且要等上游 | `cargo tree -i` |
| 换掉 `ring` 能省 TLS 体积 | **否**。`ring` 已经是最小的 provider，`aws-lc-rs` 更大；`ureq` 只在 `package_manager.rs:104,110` 一处使用，而 HTTPS 是 effect 包安装的**安全属性**（`:1935` 显式拒绝 `http://`），不是偶然依赖 | 同上 |
| 去掉 `tiff`/`webp` 省 0.2 MB | **不建议**。两者都是用户可见的静图导入格式（`media/lib.rs:104`），`text.rs:625` 的 emoji 加载也接受 png/bmp/jpg/gif | 代码路径 |
| `freya-nle-carla` 是死代码 | **否**。966 行，`libloading` 有 4 处引用，被 audio 和 app 使用；只是本次 macOS 包没找到 `carla-discovery-native` 所以处于休眠。体积可忽略 | `BUILD.py:2158` |
| `tracing` 是没用的依赖 | **半否**。源码 0 引用，但它的唯一作用是打开 `tracing/log` feature，把 winit 内部事件接到 `log`。留着，但值得加一行注释，免得下一个审计的人删掉 | `freya-nle/Cargo.toml:24-26` |
| `--all-features` 扩大了测试覆盖 | **否**。没有一个成员声明 `[features]` | 9 个 manifest |

---

## 收益汇总

### 体积（实测 T0，其余为推算）

| 阶段 | 动作 | 二进制 | dylib | bundle | zip（推算） |
| --- | --- | --- | --- | --- | --- |
| T0 现状 | — | 48.60 MB | 19.28 MB | **68.46 MB** | 23 MB |
| T1 | + 0.1 strip + 0.2 | 31.40 MB | 19.28 MB | **50.76 MB（−25.8%）** | ~17 MB |
| T2 | + 1.1 LTO/cgu | ~28.40 MB | 19.28 MB | **48.26 MB（−29.5%）** | ~16 MB |
| T3 | + 2.1~2.2 FFmpeg 收敛 | ~28.40 MB | ~16.3 MB | **~45.3 MB（−33.8%）** | ~15 MB |
| T4 | + 2.3~2.4 深收敛 | ~28.40 MB | ~11.3 MB | **~40.3 MB（−41%）** | ~13.6 MB |

体积构成（68.46 MB）：符号表 **17.70 MB（25.9%）**、FFmpeg dylib **19.28 MB（28.2%）**、
真实代码 `__text` **23.53 MB（34.4%）**、只读数据 5.07 MB（7.4%）、资源 0.59 MB（0.9%）。
T1–T3 打的是 54% 的份额；资源目录和依赖裁剪加起来也碰不到 2%。

### 运行时

按证据强度排序，收益不在同一数量级：

1. **3.1 + 3.2**（编辑双拷贝 + 全场景重烘焙）——所有编辑手势的地板成本，且是三个 planner 的乘数。
2. **4.2**（文本/形状 clip 的栅格缓存）——静态字幕场景下最直接的一笔，且实现隔离在 decode worker 内。
3. **5.1 + 5.7**（行 churn + 多余的全窗重绘）——播放时每帧都在付。
4. **4.3 + 4.4**（导出回读串行 + 整帧拷贝）——只影响导出吞吐，但差额很大。
5. **4.5 + 4.6**（每层一个 pass + 全分辨率拷贝）——随图层数线性放大。

## 建议的执行顺序

1. **批次 0 全做**（含已实测的 −17.19 MB）——不需要重新编译就能验证 strip，其余是清理。
2. **批次 1 的 1.1、1.2、1.4**——改配置，风险低，同时是后续所有运行时改动的性能乘数。
3. **6.1 建基准**——在碰批次 3/4 之前必须有数字。
4. **批次 2 的 2.1、2.2**——configure 行改动，低风险拿 2.5~3.5 MB。
5. **批次 3 按 3.1→3.2→3.3→3.4 顺序**，每步用 6.1 的基准复测。
6. **批次 4 的 4.2 先做**（隔离性最好、收益明确），再 4.1、4.3、4.4。
7. **批次 5 的 5.7、5.1 先做**（改动小、每帧都受益），其余按视口内的实际卡顿点推进。
8. **批次 6 的 6.2、6.3** 只在构建时间成为痛点时才做，不要为了「整洁」提前拆。
