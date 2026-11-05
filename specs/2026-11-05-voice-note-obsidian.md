# 规格：语音随手记（写入 Obsidian 日记）

## 背景与目标

想到一件事，又不想切到笔记应用时，按一个快捷键说出来，内容就进当天的 Obsidian 日记，当前窗口不受任何影响：不粘贴、不抢焦点、不碰剪贴板。

做成后：按 `voice_note` 快捷键录一段话，文字（经后处理）带时间追加到当天日记；日记不存在时按用户的模板创建；开头说「待办」的内容写成 Obsidian Tasks 能识别的任务。

## 非目标

- 不支持 Obsidian 以外的笔记应用，但设计上只依赖「一个文件夹 + 日记配置」。
- 不用 `obsidian://` URI、不依赖任何 Obsidian 插件，也不要求 Obsidian 正在运行。
- 不走语音命令的 shell 通道。`voice_command.rs` 的 `$1` 把口述内容原样拼进 shell，用来写笔记有命令注入风险。
- 不在普通听写里识别「记一下」这类触发词。
- 不做多库切换、自定义条目模板。
- 统计页不新增分类：随手记按 `DictationKind::Dictation` 计入，同类的统计改动由另一个会话进行，这里不碰统计页。

## 假设

1. 独立快捷键触发，默认关闭（与 `voice_command_enabled` 一致），默认键 macOS `option+shift+n`，其他平台 `ctrl+shift+n`。
2. 条目写在日记的 `### 随手记` 小节下；没有就在文件末尾新建。小节名可在设置里改。
3. 条目格式 `- HH:MM 内容`，时间取录音停止时的本地时间。
4. 「待办」前缀写成 `- [ ] 内容`，不带时间（带时间会污染 Tasks 列表）。
5. 随手记不碰光标，所以可以和听写并行，不取输出票；也不是独占绑定。

## 现状

用户的库（用于人工验证，代码里不得写死）：

- 路径 `/Users/mayu/obsidian/misaka`，登记在 `~/Library/Application Support/obsidian/obsidian.json` 的 `vaults[*].path`，当前库 `open: true`。
- `.obsidian/daily-notes.json`：`{"template": "Obsidian 模板/日记模板", "folder": "02-起居注", "format": "YYYY/MM/YYYY-MM-DD"}`。所以当天日记是 `02-起居注/2026/11/2026-11-05.md`，模板是 `Obsidian 模板/日记模板.md`。
- 模板内容是 `### 任务` 加一个 ` ```tasks ` 代码块（`not done` 查询），因此 `- [ ]` 条目会出现在这个查询里。
- 启用了 `remotely-save` 同步，文件可能被外部修改。

可复用的代码：

| 位置                                                                                               | 复用什么                                                                                                                                                                                                                               |
| -------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `src-tauri/src/actions.rs`                                                                         | `start_recording_session`、`stop_capture`、`transcribe_stopped_recording`、`FinishGuard`、`CaptureRelease`、`process_transcription_output`、`complete_unless_cancelled`、`PipelineTimings`。流程照 `stop_and_process_voice_command` 写 |
| `src-tauri/src/settings.rs`、`shortcut/mod.rs`、`shortcut/tauri_impl.rs`、`shortcut/handy_keys.rs` | `voice_command` 的绑定定义、启用开关、注册过滤（`id == "voice_command" && !enabled`）。`voice_note` 照抄这条路径                                                                                                                       |
| `src-tauri/src/transcription_coordinator.rs`                                                       | `is_transcribe_binding` 加入 `voice_note`；`is_exclusive_binding` 不加                                                                                                                                                                 |
| `src-tauri/src/notices.rs`、`src/lib/notices.ts`                                                   | `NoticeCode::VoiceEditFailed` 的全部接线（托盘文案生成也有一份），照着加 `VoiceNoteFailed`                                                                                                                                             |
| `src/components/settings/VoiceCommandSettings.tsx`、`advanced/AdvancedSettings.tsx`                | 设置区块的写法和位置                                                                                                                                                                                                                   |
| `tauri-plugin-dialog`、`@tauri-apps/plugin-dialog`                                                 | 选文件夹，已是依赖                                                                                                                                                                                                                     |
| `tempfile`                                                                                         | 已是 dev 依赖，文件测试用                                                                                                                                                                                                              |

## 设计

### 1. 设置（`settings.rs`）

```rust
pub voice_note_enabled: bool,          // 默认 false
pub voice_note_vault_path: Option<String>,  // 默认 None
pub voice_note_section: String,        // 默认 "随手记"
```

都用 `#[serde(default = ...)]`，不抬 `CURRENT_SETTINGS_SCHEMA_VERSION`。

新命令：

```rust
/// 读 obsidian.json，返回登记的库路径，当前打开的排最前。读不到返回空列表。
#[tauri::command] #[specta::specta]
pub fn detect_obsidian_vaults() -> Vec<String>;
```

设置界面：开关、快捷键、库路径（打开开关时若未设置，自动填入检测到的第一个；旁边有「选择文件夹」按钮）、小节名。

### 2. 写入模块（新文件 `src-tauri/src/voice_note.rs`）

纯函数（全部单元测试，不依赖 Tauri）：

````rust
struct DailyNoteConfig { folder: String, format: String, template: Option<String> }

/// 读 <vault>/.obsidian/daily-notes.json；文件不存在时用默认值（folder 空、format "YYYY-MM-DD"、无模板）。
fn read_daily_config(vault: &Path) -> Result<DailyNoteConfig, String>;

/// 支持 YYYY YY MM M DD D HH mm ss、ddd dddd 和 [字面量]。
/// 其他字母 token 返回 Err，绝不能生成一个错误的文件名。
fn format_moment(format: &str, at: &chrono::NaiveDateTime) -> Result<String, String>;

/// <vault>/<folder>/<formatted>.md。结果必须仍在 vault 内：任何 `..` 或绝对路径成分返回 Err。
fn daily_note_path(vault: &Path, config: &DailyNoteConfig, at: &NaiveDateTime) -> Result<PathBuf, String>;

/// 替换模板中的 {{date}} {{time}} {{title}} 及 {{date:FORMAT}} {{time:FORMAT}}。
fn render_template(template: &str, at: &NaiveDateTime, title: &str) -> String;

enum NoteKind { Note, Task }
/// 去掉「待办」前缀及其后的 ：:，,、 和空白，判定类型。只有前缀本身时算 Note，保留原文。
fn classify(text: &str) -> (NoteKind, &str);

/// Note: "- HH:MM 内容"；Task: "- [ ] 内容"。多行内容的后续行缩进 4 空格，空行跳过。
fn format_entry(kind: NoteKind, text: &str, at: &NaiveDateTime) -> String;

enum Insert { Append(String), Rewrite(String) }
/// 决定怎么写。扫描标题时跳过 ``` 或 ~~~ 代码块内的行。
fn plan_insert(content: &str, section: &str, entry: &str) -> Insert;
````

`plan_insert` 规则，`section_heading` 为 `### <section>`：

1. 没有这个标题：`Append`，内容是（必要的换行）+ 空行 + 标题 + 换行 + 条目 + 换行。
2. 有标题，其后没有同级或更高级标题（小节在文件末尾）：`Append`，内容是（必要的换行）+ 条目 + 换行。
3. 有标题，其后还有同级或更高级标题：`Rewrite`，把条目插到下一个标题之前的最后一个非空行之后。

落盘（有副作用，用 `tempfile` 测试）：

```rust
pub fn append_to_daily_note(vault: &Path, section: &str, text: &str, at: NaiveDateTime) -> Result<PathBuf, String>;
```

- 全局 `Mutex` 串行，防止两条随手记互相覆盖。
- 库目录不存在：返回 Err，**不创建**（路径写错不能静默造出一个新库）。日记的父目录可以 `create_dir_all`。
- 日记不存在：读模板（`<vault>/<template>.md`）渲染；模板缺失时内容为空，并记一条 `warn`。用 `OpenOptions::create_new` 创建；已存在（Obsidian 抢先建了）则继续，不覆盖。
- `Append`：`OpenOptions::append` 写入。**能追加就绝不重写整个文件**，这样不会和 Obsidian、同步插件的写入互相覆盖。
- `Rewrite`：记下读取时的修改时间和长度，写入前再比对；变了就重读重算，最多 3 次，仍冲突则改走小节不存在时的 `Append` 写法写到文件末尾（小节归属错一点，好过丢内容或覆盖用户的修改）。写入用同目录临时文件 + `rename`。

### 3. 流程（`actions.rs` 的 `VoiceNoteAction`）

`start`：`start_recording_session`。

`stop` 的同步部分与 `stop_and_process_voice_command` 相同，并取 `stop_at = chrono::Local::now().naive_local()`；**不取**输出票。异步部分：

```text
stop_capture → 为空或取消则结束
转录 → 失败：raise VoiceNoteFailed（detail 为错误），保存 WAV 和一条空文本历史（可重试），结束
    → 为空：结束
show_processing_overlay（owns_ui 时）
complete_unless_cancelled(后处理，settings.post_process_enabled 决定是否进行；关闭光标上下文)
    → 取消则结束
final_text = 后处理结果（失败时已回退原文）
history.save_entry（与听写相同，WAV 也保存）   // 写入失败时内容还在历史里
spawn_blocking(append_to_daily_note)
    → 成功：overlay::show_overlay_saved；计入统计（DictationKind::Dictation，post_processed 按实际）
    → 失败：raise VoiceNoteFailed（detail 为错误）
```

- 库路径未设置时：不开始录音，`start` 直接 raise `VoiceNoteFailed`，detail 说明要在设置里选库。
- 后处理失败时不额外提示失败以外的东西，照 `OutputFinish.warning` 的做法 raise `PostProcessFailed` 一次。
- 全程不调用 `utils::paste`、`type_text_at_cursor`、任何剪贴板函数，不读选区。
- 后处理强制关闭 `use_cursor_context`：焦点窗口的文字与笔记无关，既不读取也不发给模型。

### 4. 悬浮窗确认（`overlay.rs`、`RecordingOverlay.tsx`）

随手记没有可见输出，必须有确认。新增状态 `"saved"`（紧凑尺寸）：

```rust
pub fn show_overlay_saved(app: &AppHandle);
```

显示后约 1200ms 自动隐藏；只有 `OVERLAY_SHOW_GENERATION` 未变才隐藏，避免关掉新录音的悬浮窗（照 `show_overlay_notice` 的写法）。只在 `owns_ui(session)` 时显示；否则跳过，不打断正在录的下一条。

前端：`OverlayState` 加 `"saved"`，渲染一行：对勾 SVG + `t("overlay.noteSaved")`（en "Saved to daily note"，zh "已记入日记"），宽度 `--ov-work-w`，无取消按钮。不用 emoji。

### 5. 翻译

en、zh 补设置文案、`overlay.noteSaved`、`errors.voiceNoteFailed` 与 `errors.voiceNoteFailedTitle`。托盘文案生成器要求的语言照 `voiceEditFailed` 的现状补齐，保证托盘不出现空标题。其他语言的普通文案回退英文。

## 边界情况

| 情况                                                | 期望                                             |
| --------------------------------------------------- | ------------------------------------------------ |
| 库路径未设置                                        | 不录音，提示去设置                               |
| 库目录不存在（被删、外接盘未挂）                    | `VoiceNoteFailed`，不创建目录，内容留在历史记录  |
| 没有 `daily-notes.json`                             | 用默认值，写到库根目录 `YYYY-MM-DD.md`           |
| `daily-notes.json` 损坏，或 format 含不支持的 token | `VoiceNoteFailed`，不猜文件名                    |
| `folder` 或 format 含 `..`                          | `VoiceNoteFailed`，不写库外文件                  |
| 日记不存在                                          | 按模板创建后写入，`### 任务` 和代码块保留在前    |
| 模板文件缺失                                        | 建空日记后写入，记 warn                          |
| Obsidian 同时在编辑同一篇                           | 小节在末尾时只追加，不覆盖                       |
| 小节后面还有其他标题                                | 插到小节末尾；文件被改动则重试                   |
| 代码块里出现 `### 随手记` 文本                      | 不算标题                                         |
| 文件没有结尾换行                                    | 补换行，条目不粘在上一行                         |
| 多行内容（模型整理成列表）                          | 第一行带时间，其余缩进成子项，仍属同一条目       |
| 只说了「待办」                                      | 按普通条目写，内容是「待办」                     |
| 非 UTF-8 的日记                                     | `VoiceNoteFailed`，不改动文件                    |
| 录音中取消                                          | 不写入                                           |
| 转录失败                                            | 录音和一条空文本历史保留，可从历史重试；不写日记 |
| 开启了光标上下文                                    | 随手记不读当前窗口的文字                         |
| 跨午夜                                              | 按 `stop_at` 决定写到哪天，不按转录完成时间      |
| 听写和随手记交替                                    | 互不阻塞；随手记不占输出顺序                     |

## 实施步骤

1. `voice_note.rs` 纯函数与落盘，带测试。可独立验证，不接线。
2. 设置字段、绑定、`detect_obsidian_vaults`、`NoticeCode::VoiceNoteFailed`。
3. `VoiceNoteAction` 和状态机接线。
4. 悬浮窗 `saved` 状态、设置界面、翻译。

## 验收标准

**机器检查**（`src-tauri/` 下带 `CMAKE_POLICY_VERSION_MINIMUM=3.5`）：

1. `cargo test`、`cargo clippy --all-targets`（不新增警告，基线 `0f6797e4`）、`cargo fmt --check`、`bun run lint`、`bun run build`、`bun run format:check` 通过。
2. `src/bindings.ts` 由 `cargo test` 生成，含 `detectObsidianVaults`。
3. `voice_note.rs` 不含 `Command::new`、`shell`、`/Users/`、`misaka`、`obsidian://`。
4. `VoiceNoteAction` 相关代码不调用 `utils::paste`、`type_text_at_cursor`、`clipboard::`、`voice_edit::`。

**必须存在的单元测试**：

- 用户的真实配置：format `YYYY/MM/YYYY-MM-DD`、folder `02-起居注`，得到 `02-起居注/2026/11/2026-11-05.md`。
- `format_moment`：`[字面量]` 保留；不支持的 token（如 `Q`）返回 Err。
- `daily_note_path`：`..` 和绝对路径返回 Err。
- `render_template`：无占位符时原样；`{{date:YYYY}}`、`{{title}}` 被替换。
- `classify`：「待办：买牛奶」「待办 买牛奶」得到 Task；「待办事项很多」得到 Note；只有「待办」得到 Note。
- `format_entry`：时间格式；多行缩进；Task 不带时间。
- `plan_insert`：无标题、标题在末尾（`Append`）、标题后有同级标题（`Rewrite`，且插在下一标题前）、标题后只有更低级标题（`Append`）、代码块内的假标题、无结尾换行。
- `append_to_daily_note`（`tempfile`）：
  - 日记不存在时从模板创建，保留模板内容；
  - 连续两次写入顺序正确，小节不重复；
  - 库目录不存在返回 Err 且未被创建；
  - 已有文件内容逐字节保留（只多出新增部分）。
- 状态机：`voice_note` 不是独占绑定，听写在途时可立即开始。

**人工验证**（用户实机）：

- N1 开启并录一句，当天日记出现 `### 随手记` 和带时间的条目，模板内容还在，Obsidian 里能看到。
- N2 说「待办 明天给老王打电话」，日记 `### 任务` 的 Tasks 查询里出现这一条。
- N3 光标放在别的输入框里录一句：输入框和剪贴板都没变化，悬浮窗显示「已记入日记」。
- N4 Obsidian 开着这篇日记时录一句，编辑器里的内容没丢。

## 明确禁止

- 不引入新依赖；不改 `engine_supervisor/`、`paste_tx/`、统计页、`voice_command.rs` 的现有行为。
- 不把口述内容传给任何 shell。
- 不写死用户的路径。
- 不写库外文件；库目录不存在时不创建。
- 能追加时不重写文件。
- 不重构无关代码；不删除或弱化测试断言。
- 不提交，由验收方提交。代码和注释不写过程叙事。
