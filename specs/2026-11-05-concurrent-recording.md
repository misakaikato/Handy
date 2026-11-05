# 规格：并行录音（上一条未处理完即可开始下一条）

## 背景与目标

现在说完一句话后，要等转录、后处理、粘贴全部结束才能开始下一条录音，期间的按键只会被记下、等流程结束才生效。用户希望连续口述时不被打断。

做成后：听写（`transcribe`、`transcribe_with_post_process`）录音停止、麦克风释放后，立刻可以开始下一条；多条听写同时处于转录或后处理阶段；文字严格按说话顺序输出到光标处。

## 非目标

- 不让转录本身并行。模型只有一个工作进程（`src-tauri/src/engine_supervisor/supervisor.rs` 顶部注释），转录在引擎队列里排队；只有后处理（LLM 请求）并行。
- 不让语音改写（`voice_edit`）、语音命令（`voice_command`）参与并行（理由见「假设」）。
- 不记忆录音时的焦点窗口。文字落在输出那一刻的焦点窗口。
- 不加设置开关，这是唯一行为。
- 不支持多条同时录音，麦克风同一时间只录一条。

## 假设

1. **输出顺序**：严格按录音停止的先后。后一条先处理完也要等前一条输出完。前一条失败、为空或被取消时，后一条立即接上。
2. **语音改写和语音命令独占**：它们开始时要求没有任何流程在途，在途期间按下则记住、排空后启动（即现有的等待行为）；它们在途时按听写键同样记住。原因：语音改写在开始录音时读取选区、最后粘贴覆盖选区，前一条听写此时粘贴会冲掉选区；选区读取还可能模拟 Cmd+C，与粘贴争剪贴板；语音命令可能长时间停在确认窗口，不能占住输出队列。
3. **取消分层**：录音中取消只丢弃当前这条，在途的不受影响；没有录音时取消，清掉全部在途流程。
4. **按住说话期间不输出**：状态机认为触发键还按着时，输出等到松手。按住的修饰键可能和模拟的 Cmd+V 或直接打字叠加（这是推断，未实测；代价只是文字晚到）。切换模式下录音键不按着，文字可在录下一条时落下。
5. **历史记录按输出顺序写入**，写入时机从「后处理结束」改到「轮到输出时」。

## 现状

| 位置                                           | 现状                                                                                                                                                                                                                                                                                                                                                  | 本次处理                                                                     |
| ---------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------- |
| `src-tauri/src/transcription_coordinator.rs`   | 纯状态机 `CoordinatorState`，`Stage::{Idle,Recording,Processing}`。`Processing` 持续到整条流程结束，期间走 `classify_busy_input` 的记住/忘记逻辑。`Effect` 由协调线程执行                                                                                                                                                                             | 改造，见设计 1；`classify_busy_input`、`PendingPress`、`PendingRelease` 复用 |
| `src-tauri/src/actions.rs`                     | 三条流程 `stop_and_process_transcription`、`VoiceEditAction::stop`、`stop_and_process_voice_command`。`rm.stop_recording`、`tm.transcribe_recording` 直接阻塞在 tokio 任务里。`RECORDING_SESSION`、`owns_ui`、`finish_session_ui`、`raise_for_session`、`FinishGuard`、`OutputFinish`、`paste_and_finish`、`StreamTyper`、`complete_unless_cancelled` | 改造                                                                         |
| `src-tauri/src/managers/transcription.rs`      | `StreamRouter` 单路由；`start_stream` 在 `active_stream_worker != 0` 时拒绝；`finalize_live` 在流程里才取走路由；`cancel_stream`；`maybe_unload_immediately`；空闲卸载线程（约 330 行）                                                                                                                                                               | 改造，见设计 3                                                               |
| `src-tauri/src/managers/transcription/live.rs` | `StreamSession::begin` 的 `on_progress` 向悬浮窗发预览文字，`tm.stream_active.store(true)`                                                                                                                                                                                                                                                            | 增加预览开关                                                                 |
| `src-tauri/src/managers/audio.rs`              | `cancel_recording` 同时丢弃录音并递增全局 `cancel_generation`；`stop_recording`；`last_input_silent`                                                                                                                                                                                                                                                  | 拆分，见设计 4                                                               |
| `src-tauri/src/utils.rs`                       | `cancel_current_operation`：全局取消，调用方是取消快捷键（`actions.rs` 的 `CancelAction`）、`lib.rs` 两处、`commands/mod.rs`                                                                                                                                                                                                                          | 分层，见设计 4                                                               |
| `src-tauri/src/clipboard.rs`                   | `paste` 有 `PASTE_LOCK` 串行。`paste_via_clipboard` 读当前剪贴板作为待恢复内容，`spawn_clipboard_restore` 延迟恢复，靠 `CLIPBOARD_GENERATION` 判新旧                                                                                                                                                                                                  | 修复，见设计 6                                                               |
| `src-tauri/src/paste_tx/`                      | 可靠粘贴（调试开关，默认关），`flush_pending` 已处理连续粘贴                                                                                                                                                                                                                                                                                          | 不动                                                                         |
| `src-tauri/src/auto_learn.rs`                  | `schedule_after_paste` 延迟后比对文本，无后者覆盖前者的机制                                                                                                                                                                                                                                                                                           | 修复，见设计 7                                                               |
| `src-tauri/src/overlay.rs`、`notices.rs`       | `show_overlay_notice`、`OVERLAY_NOTICE_GENERATION`、`OVERLAY_SHOW_GENERATION`                                                                                                                                                                                                                                                                         | 增加查询函数                                                                 |
| `Cargo.toml`                                   | 平台依赖已有 tokio `sync`、`time` 等，通用依赖为 `["process","rt"]`                                                                                                                                                                                                                                                                                   | 通用依赖加 `sync`                                                            |

## 设计

### 1. 协调状态机（`transcription_coordinator.rs`）

把 `Stage::Processing` 改名为 `Stage::Stopping`：只表示「已发出 Stop，麦克风尚未释放」。

`CoordinatorState` 增加字段：

```rust
in_flight: usize,            // 已发出 Stop 且未结束的流程数
exclusive_in_flight: bool,   // 其中有 voice_edit / voice_command
```

新增纯函数与方法：

```rust
fn is_exclusive_binding(id: &str) -> bool; // "voice_edit" | "voice_command"

/// 此刻这个绑定的按键不能开始录音，要走记住/忘记逻辑。
fn busy_for(&self, binding_id: &str) -> bool {
    match self.stage {
        Stage::Stopping => true,
        Stage::Idle => self.in_flight > 0
            && (self.exclusive_in_flight || is_exclusive_binding(binding_id)),
        Stage::Recording(_) => false,
    }
}

/// 触发键还按着且应当阻挡听写输出：未锁定的录音，或未锁定的听写待启动按键。
/// 等待独占绑定的待启动按键不算：它要等听写全部输出才能启动，算上就成了自己等自己。
fn key_believed_down(&self) -> bool;
```

变更：

- `on_input`：`if let Stage::Processing = self.stage` 改为 `if self.busy_for(&input.binding_id) || self.pending_press.is_some()`，内部逻辑不变。已有待启动按键时不能越过它开始录音，否则那个按键的松开事件没有地方处理，会一直停留在「按着」。`held_binding`：`Recording(id)` 取 `id`，其余取 `pending_press` 的绑定。
- `run_effect` 执行 `Effect::Start` 前先调用一次 `set_key_down`：开始录音可能要打开麦克风，耗时期间键已按下。
- `on_grace_expired`：`Recording(id)` 且匹配时走 `finish_hold`，否则调用 `finish_pending_hold`（无待启动按键时它什么也不做）。
- `begin_processing`：`stage = Stopping`，`hold = None`，`in_flight += 1`，绑定独占时置 `exclusive_in_flight = true`。
- `on_processing_finished` 拆成：
  - `on_capture_released() -> Option<Effect>`：`Stopping` 转 `Idle`，然后 `try_start_pending()`。
  - `on_pipeline_finished() -> Option<Effect>`：`in_flight` 饱和减一，归零时清 `exclusive_in_flight`，然后 `try_start_pending()`。
  - `try_start_pending`：仅当 `stage == Idle`、有 `pending_press` 且 `!busy_for(该绑定)` 时启动；否则保留。
- `on_cancel`：判断条件中的 `Processing` 换成 `Stopping`，`in_flight` 不动（在途任务收尾时自己上报）。
- `Command::ProcessingFinished` 改为 `Command::CaptureReleased` 和 `Command::PipelineFinished`；`notify_processing_finished` 改为 `notify_capture_released` 和 `notify_pipeline_finished`。
- 运行循环中 `RecordingPhase::Cancelled` 的 `busy` 条件改为 `recording_was_active || stage == Stopping || in_flight > 0`。
- 运行循环每处理完一条命令（含宽限到期）调用 `output_order::global().set_key_down(state.key_believed_down())`。

### 2. 输出顺序（新文件 `src-tauri/src/output_order.rs`）

核心为不依赖 Tauri 的结构，便于单元测试；进程内用一个全局实例。

```rust
pub struct OutputOrder { /* Mutex 内：next_ticket, serving, 已完成但未轮到的集合（BTreeSet）；
                            tokio::sync::watch：serving、key_down */ }

impl OutputOrder {
    pub fn new() -> Arc<Self>;
    pub fn issue(self: &Arc<Self>) -> OutputTicket;
    pub fn set_key_down(&self, down: bool);
}

pub struct OutputTicket { /* id + Arc<OutputOrder> */ }

impl OutputTicket {
    /// 轮到自己且没有按键按着。非阻塞。
    pub fn may_output_now(&self) -> bool;
    /// 等到 may_output_now 为真。
    pub async fn wait_ready(&self);
}
impl Drop for OutputTicket { /* 标记完成；serving 跳过所有已完成的号；通知等待者 */ }

pub fn global() -> &'static Arc<OutputOrder>;
```

- 取号在 `stop_and_process_transcription` 同步部分（协调线程上、`spawn` 之前），保证号序等于停止顺序。
- 票持有到输出完成，任何路径（失败、为空、取消、panic）随 Drop 释放，后一条立即接上。

### 3. 转录管理器（`managers/transcription.rs`、`live.rs`）

**分离实时解码。** 新增：

```rust
/// 已停止录音的实时解码。只能完成一次；Drop 时放弃（置 cancelled 并发送 Cancel）。
pub struct LiveDecodeHandle { route: Option<Route> }

pub fn detach_live(&self) -> Option<LiveDecodeHandle>; // router.take()，并关闭预览
pub fn transcribe_recording(&self, samples: Vec<f32>, live: Option<LiveDecodeHandle>)
    -> Result<Transcription>;
```

`finalize_live` 改为消费 `LiveDecodeHandle`。

**串行实时解码。** 引擎同一时间只有一个活动流，所以后一个工作线程要等前一个结束：

- 增加 `last_stream_worker: Arc<Mutex<Option<JoinHandle<()>>>>`。`start_stream` 取出旧句柄，新线程先 `join` 旧句柄再运行 `run_stream_worker`，再把新句柄存回。音频帧在通道里排队，不会丢失（现有语义）。
- `start_stream` 只在 `router.is_open()` 时拒绝，不再看 `active_stream_worker`；`active_stream_worker` 改为记录**最新**工作线程 id（直接 `store`）。
- `StreamWorkerGuard` 和 `live.rs` 中的 `stream_active.store(true)`：只有最新工作线程才能改写 `stream_active`。
- **`Route` 增加 `worker_id`，`StreamRouter::clear` 改为 `clear_for(worker_id)`，只清自己的路由。** 否则排队的旧工作线程会清掉新录音的路由。
- 工作线程启动时若发现自己已被取消（`cancelled` 为真）或通道已关闭，直接退出，不开始解码。

**隔离预览。** `Route` 增加 `preview_open: Arc<AtomicBool>`，传入 `LiveSession::begin` 和 `StreamSession::begin`；`on_progress` 在其为假时不调用 `emit_stream_text`（性能统计照常）。`detach_live` 和 `cancel_stream` 把它置假。

**保留模型。** 增加 `pipeline_refs: Arc<AtomicUsize>` 及 `retain_for_pipeline()`、`release_for_pipeline()`。

- `maybe_unload_immediately`：`pipeline_refs > 0` 或正在录音（查法同空闲线程）时直接返回。
- 空闲卸载线程：`pipeline_refs > 0` 视同活动。

### 4. 取消分层（`managers/audio.rs`、`utils.rs`）

把 `cancel_recording` 拆成：

```rust
/// state 为 Recording 时丢弃录音并返回 true。不递增 cancel_generation。
pub fn cancel_capture(&self) -> bool;
/// 递增 cancel_generation：所有在途流程都会看到取消。
pub fn cancel_pipelines(&self);
```

`cancel_current_operation`：

```text
unregister_cancel_shortcut
if rm.cancel_capture():              // 第一层：只丢弃当前录音
    tm.cancel_stream()
    pipeline_ui 的 abandon_session 并应用结果
    tm.maybe_unload_immediately
    coordinator.notify_cancel(true)
else:                                // 第二层：清掉全部在途
    rm.cancel_pipelines()
    tm.cancel_stream(); tm.cancel_transcription()
    pipeline_ui 的 cancel_all，托盘 Idle，隐藏悬浮窗
    tm.maybe_unload_immediately
    coordinator.notify_cancel(false)
```

`Stopping` 状态下 `cancel_capture` 返回 false，走第二层（与现有的「停止中取消」一致）。

### 5. 悬浮窗与托盘归属（新文件 `src-tauri/src/pipeline_ui.rs`）

替换 `RECORDING_SESSION`（删除）。一把锁保护全部判断，决策为纯函数：

```rust
#[derive(Default)]
struct PipelineUi {
    session: u64,
    owner_alive: bool,   // 最新会话还在录音或处理
    pipelines: usize,
    cancelled: bool,     // 全局取消后，收尾中的任务不再显示「处理中」
}

enum UiSettle { Keep, ShowWorking, Idle }

impl PipelineUi {
    fn begin_session(&mut self) -> u64;              // session += 1, owner_alive = true, cancelled = false
    fn begin_pipeline(&mut self) -> u64;             // pipelines += 1，返回当前 session
    fn abandon_session(&mut self) -> UiSettle;       // owner_alive = false, 然后 settle
    fn end_pipeline(&mut self, s: u64) -> UiSettle;  // pipelines 饱和减一；s 是当前会话时 owner_alive = false；然后 settle
    fn cancel_all(&mut self);                        // owner_alive = false, cancelled = true
    fn settle(&self) -> UiSettle {
        // owner_alive → Keep；pipelines > 0 → (cancelled ? Keep : ShowWorking)；否则 Idle
    }
}
pub fn owns_ui(session: u64) -> bool;
```

`UiSettle` 的应用（一个函数）：

- `ShowWorking`：托盘 `Transcribing`；悬浮窗 `show_transcribing_overlay`，除非正在显示通知。
- `Idle`：托盘 `Idle`；`hide_recording_overlay`，除非正在显示通知。
- `overlay.rs` 增加 `pub fn is_notice_showing() -> bool`（`OVERLAY_NOTICE_GENERATION == OVERLAY_SHOW_GENERATION`，且确有通知显示过）。

调用点：

- `start_recording_session`：`begin_session` 取代 `RECORDING_SESSION.fetch_add`。启动失败分支调用 `abandon_session` 并应用（通知由现有 `notices::raise` 显示）。
- `FinishGuard` 改为 `FinishGuard { app, tm, session }`，提供 `FinishGuard::new`（调用 `begin_pipeline`、`tm.retain_for_pipeline`），在三条 stop 函数的同步部分创建。`Drop` 依次：`end_pipeline` 并应用、`tm.release_for_pipeline`、`tm.maybe_unload_immediately`、`notify_pipeline_finished`、`trim_freed_memory`。
- **删除 `finish_session_ui` 及其全部调用**，收尾统一走 `FinishGuard::drop`。`OutputFinish::complete` 里的隐藏悬浮窗、设置托盘也删除。保留 `raise_for_session`，改用新的 `owns_ui`。
- `OutputFinish` 增加字段 `_guard: FinishGuard`、`_ticket: Option<OutputTicket>`，随粘贴线程一起结束，保证流程在粘贴完成后才算结束。
- 过程中的 `show_processing_overlay`、`tm.emit_stream_working`、`show_transcribing_overlay`：都先判断 `owns_ui(session)`。

### 6. 剪贴板连续粘贴（`clipboard.rs`）

问题：第二次粘贴落在第一次恢复之前，会把第一条转录当作「原始内容」保存并取消第一次恢复，用户原来的剪贴板丢失。

修复：增加 `PENDING_RESTORE: Mutex<Option<PendingRestore>>`，含 `ticket` 和待恢复内容。

- `paste_via_clipboard` 开始时：若有待恢复项且 `ticket == latest_clipboard_generation()`，取走它作为这次的待恢复内容，不再读剪贴板；否则丢弃它并照常读取。
- 成功路径把内容放进 `PENDING_RESTORE`，`spawn_clipboard_restore` 到期后，票未过期才取走并写回。
- 其他写入者（如 `send_copy_key`）递增代号后，旧的待恢复项自动失效，不被继承。
- `CopyToClipboard` 模式和失败同步恢复路径：确保不留下待恢复项。
- 判定逻辑写成不依赖 Tauri 的纯函数并测试。

### 7. 自动学词（`auto_learn.rs`）

连续输出时，前一条的延迟比对会把后一条的文字当成用户的修改。增加 `LEARN_GENERATION: AtomicU64`：`schedule_after_paste` 递增并记下，延迟结束时若不是最新就放弃本次学习。

### 8. 流程改造（`actions.rs`）

三条流程共用的停止序列（**顺序不能变**）：

```text
同步部分（协调线程）：
    invalidate_recording_readiness, unregister_cancel_shortcut, 托盘/悬浮窗, remove_mute, 停止提示音
    cancel_generation = rm.cancel_generation()
    guard = FinishGuard::new(...)            // 同时拿到 session
    capture = CaptureRelease::new(app)       // Drop 时 notify_capture_released，只发一次
    ticket = 仅听写：output_order::global().issue()
    spawn:
        samples = spawn_blocking(rm.stop_recording(...)).await
        input_silent = rm.last_input_silent()     // 听写路径
        live = tm.detach_live()
        drop(capture)                             // 此后下一条录音可以开始
        ...
```

- `CaptureRelease` 是 RAII 结构，提前返回或 panic 时也会释放。
- **麦克风释放之后，流程内不得再调用 `tm.cancel_stream()`**，它作用于当前路由，可能打断下一条录音。所有提前返回路径直接丢弃 `live`（`LiveDecodeHandle::drop` 负责放弃）。
- `tm.transcribe_recording(samples, live)` 用 `spawn_blocking` 跑，避免多条流程占满 tokio 工作线程；`JoinError` 按转录失败处理。

听写路径的输出段：

```text
转录 → 后处理（流式或非流式）→ 钩子（仅非流式）
    → complete_unless_cancelled(ticket.wait_ready())   // 取消则退出
    → hm.save_entry                                    // 从等待之前移到这里
    → 粘贴或收尾
```

- 钩子在等待之前运行，慢钩子不占输出顺序。
- 历史记录内容仍是钩子之前的文本。
- `queued` 记录 `wait_ready` 耗时，写入 `PipelineTimings`：`record` 的 `total_ms` 和 `log` 的 `total` 都减去它，`log` 增加 `queue=…ms`；否则排队时间会抬高统计页的耗时。
- `post_process` 耗时在等待之前结算。

流式路径（`stream_post_process_and_type`、`StreamTyper`）：

- 函数增加 `ticket: &OutputTicket` 参数，`StreamTyper` 持有它。
- `flush` 开头：`!ticket.may_output_now()` 时直接返回，文字留在 `pending`。
- 流结束后 `finish_stream`，然后 `complete_unless_cancelled(ticket.wait_ready(), is_cancelled)`，取消返回 `StreamedPipeline::Cancelled`；再 `flush` 和 `finalize`。
- `FailedBeforeOutput`、`Unavailable` 不需要等待，由外层统一等待。
- 主线程打字派发是先进先出的，票在派发之后释放即可保证后一条在其之后。

WAV 文件名：`format!("handy-{}.wav", chrono::Utc::now().timestamp())` 改为带毫秒和会话号（`handy-{毫秒}-{session}.wav`），避免同一秒内两条互相覆盖。代码中没有解析这个文件名的地方；文件名前缀不变。三处其余逻辑不变。

### 9. 悬浮窗的排队形态

悬浮窗要能区分「前面没有任务」和「前面还有句子在处理」。

- `PipelineUi::backlog()` 是唯一数据源：录音中为全部在途条数；自己已进入处理或会话已结束时，减去正在显示的那一条；全局取消后为 0。
- 每次变化通过 `overlay-backlog` 事件发给悬浮窗窗口，排在主线程队列里，保持和显示状态的先后顺序。
- 录音行：`backlog > 0` 时，药丸变宽（`--ov-queue-w`），左侧圆点换成转圈图标和「N 条处理中」。`backlog == 0` 时外观与原来完全相同。
- 处理行：`backlog > 0` 时，取消按钮左侧显示 `+N`。

## 边界情况

| 情况                                                         | 期望                                                                                                                                               |
| ------------------------------------------------------------ | -------------------------------------------------------------------------------------------------------------------------------------------------- |
| A 处理中开始 B，B 先处理完                                   | B 等 A 输出后才输出                                                                                                                                |
| A 转录失败或结果为空                                         | A 的通知照常（A 不是当前会话时不占悬浮窗），B 立即可输出                                                                                           |
| B 录音中取消                                                 | 只丢弃 B；A 继续并正常输出；悬浮窗显示处理中，托盘 Transcribing                                                                                    |
| B 已取消后再取消一次                                         | 清掉 A，悬浮窗隐藏，托盘 Idle，A 不输出                                                                                                            |
| 只有 A 在途时取消                                            | 与现有行为相同。取消快捷键只在录音时注册，所以这一层要通过托盘菜单、悬浮窗或 `--cancel` 触发                                                       |
| 转录失败                                                     | 失败记录立即写入历史，不等待输出顺序，并立即放行后一条                                                                                             |
| 麦克风释放前按下一条（如设置了 `extra_recording_buffer_ms`） | 按键被记住，释放后立即开始                                                                                                                         |
| 按住说话，A 已就绪但 B 的键还按着                            | A 在松手后输出                                                                                                                                     |
| 切换模式，A 已就绪且 B 在录音                                | A 立即输出                                                                                                                                         |
| 听写在途时按语音改写或语音命令                               | 记住，全部结束后启动。按住说话模式下，键要按到听写输出完才会启动；提前松开视为完成的按住，不启动。等待期间按键不阻挡听写输出（与修改前的行为一致） |
| 已记住语音改写或语音命令时按听写键                           | 忽略，只记一个按键                                                                                                                                 |
| 听写录音中按语音改写或语音命令                               | 忽略（沿用「其他绑定正在录音」的规则）                                                                                                             |
| 语音改写或语音命令在途时按听写                               | 记住，结束后启动                                                                                                                                   |
| B 的实时解码在等 A 结束                                      | 音频帧排队不丢，B 结束录音时依次解码                                                                                                               |
| 实时解码模型：A 收尾时 B 在录音                              | B 的悬浮窗不出现 A 的预览文字                                                                                                                      |
| 「立即卸载模型」设置                                         | 还有录音或在途流程时不卸载，最后一条结束才卸载                                                                                                     |
| 连续粘贴多条                                                 | 最终剪贴板是第一条粘贴之前的内容（`CopyToClipboard` 模式除外）                                                                                     |
| 同一秒内两条录音                                             | WAV 不互相覆盖                                                                                                                                     |
| 外部触发（SIGUSR2、CLI）                                     | 边沿计数不乱，A 处理中再次触发开始 B                                                                                                               |
| 输出途中用户切换窗口                                         | 文字落在当时的焦点窗口（已知限制）                                                                                                                 |
| 流程 panic                                                   | `CaptureRelease`、`FinishGuard`、`OutputTicket` 随 Drop 释放，不会卡死后续录音                                                                     |

## 实施步骤

顺序依赖 1 → 2 → 3 → 4，每步结束 `cargo check` 和相关测试要通过。

1. **独立修复**：设计 6、7，WAV 文件名，`Cargo.toml` 加 `sync`。
2. **纯逻辑模块**：`output_order.rs`、`pipeline_ui.rs` 及单元测试。
3. **转录与音频管理器**：设计 3、4 的管理器部分。`transcribe_recording` 新签名后，调用方先传 `tm.detach_live()` 保持可编译。
4. **状态机与流程接线**：设计 1、4（`cancel_current_operation`）、5、8，重写受影响的状态机测试。

## 验收标准

**机器检查**（`src-tauri/` 下带 `CMAKE_POLICY_VERSION_MINIMUM=3.5`）：

1. `cargo test` 全部通过；`cargo clippy --all-targets` 不增加警告（基线：提交 `ea1093b6` 的结果）；`cargo fmt --check`、`bun run lint`、`bun run build`、`bun run format:check` 通过。
2. `git grep -nE 'RECORDING_SESSION|finish_session_ui|Stage::Processing|notify_processing_finished|ProcessingFinished'` 在 `src-tauri/src` 下无结果。
3. `actions.rs` 中，`drop(capture)` 之后的代码不出现 `tm.cancel_stream()`（`start_recording_session` 的启动失败分支不算）。

**必须存在的单元测试**（名称可调整，语义不可缺）：

状态机：

- 听写 Stop 后、`CaptureReleased` 前按键被记住，收到 `CaptureReleased` 后启动，此时 `in_flight == 1`。
- `CaptureReleased` 后、流程未结束时按听写键立即 `Effect::Start`。
- 听写在途时按 `voice_edit` 被记住，`CaptureReleased` 不启动它，最后一个 `PipelineFinished` 才启动。
- `voice_command` 在途时按听写被记住。
- 三条流程在途：两次 `PipelineFinished` 不启动独占绑定，第三次才启动。
- 取消清除待启动按键，`in_flight` 不变。
- `key_believed_down`：按住说话录音中为真；切换模式录音中为假；轻点锁定后为假；`Stopping` 为假；未锁定的待启动按键为真。

输出顺序：

- 号 2 先 `wait_ready` 会挂起，号 1 Drop 后完成。
- 号 2 先 Drop、号 1 后 Drop，`serving` 跳到 3。
- `set_key_down(true)` 时 `may_output_now` 为假，`wait_ready` 挂起，置假后完成。

界面决策（`PipelineUi`）：

- A 在途开始 B 录音：A 结束返回 `Keep`。
- B（当前会话）先结束、A 未结束：返回 `ShowWorking`；A 结束返回 `Idle`。
- `abandon_session` 且 A 在途：返回 `ShowWorking`。
- `cancel_all` 后在途任务结束：非最后一个返回 `Keep`，最后一个返回 `Idle`。
- 两条同时结束的任意顺序，最后一个都返回 `Idle`。

剪贴板：

- 有效待恢复项被第二次粘贴继承，不读剪贴板。
- 代号被其他写入者递增后，待恢复项不被继承。

转录管理器（不需要模型）：

- `StreamRouter::clear_for` 不清其他工作线程的路由。
- 丢弃未完成的 `LiveDecodeHandle` 会置 `cancelled` 并让工作线程退出。

已有测试中，凡因语义改变而修改或删除的，在汇报中逐条列出原断言和理由。

**人工验证**（自动化做不到，由用户实机执行）：

- M1 切换模式：说第一句 → 停止 → 立刻开始第二句 → 停止。两段文字按顺序出现，顺序不乱。
- M2 开启后处理：第一句说长、第二句说短，第二句先处理完也排在后面。
- M3 按住说话：第一句松手后立刻按住说第二句，第一句的文字在第二次松手后才出现，无误触发。
- M4 第二句录音中按 Esc：第二句丢弃，第一句正常输出。
- M5 复制一段文字 → 连续说两句 → 粘贴：得到原先复制的内容。
- M6 听写处理中按语音改写：等听写输出后才开始，选区处理正确。

## 明确禁止

- 不引入规格外的依赖（tokio 的 `sync` feature 除外）。
- 不改引擎（`engine_supervisor/`）、`paste_tx/`、前端、设置项。
- 不重构无关代码，不改动 `classify_busy_input` 的语义。
- 不用超时、`sleep` 轮询或吞错误来规避竞态。
- 不留第二套计数或判断：界面归属只看 `PipelineUi`，准入只看 `CoordinatorState`，模型保留只看 `pipeline_refs`。
- 不删除或弱化测试断言来过测试。
- 不提交，由验收方提交。
- 代码和注释中不写「已修复」「改为」这类过程叙事。
