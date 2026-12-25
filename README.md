# JackVoice

> ## 📍 这是 JackVoice 的哪个项目？
>
> **macOS 桌面端。** 全局快捷键说话，文字落到当前输入位置。
>
> | 仓库 | 平台 / 形态 | 状态 |
> |---|---|---|
> | **JackVoice**（本仓库） | macOS · 桌面听写 App | ✅ 现役 |
> | [JackVoiceIME](https://github.com/JackAIStudio/JackVoiceIME) | Android · 输入法（键盘 + 语音一体） | ✅ **手机端唯一交付** |
> | JackAndroidVoice | Android · 独立 App + 悬浮球 | ⛔️ 已停止分发，别用 |
>
> 手机端不要看本仓库。两边共用同一套火山 API Key / 热词表 / 词库（通过 TOS 同步），
> 但代码完全独立，不存在平台混编。

JackVoice 是一个开源桌面语音听写工具。按一次全局快捷键开始说话，再按一次结束，应用会尝试把转写结果插入当前输入位置。粘贴失败时，胶囊会保留文字，供你重试或复制。

它不是系统输入法，也不提供大模型润色。当前目标是把“采音、实时转写、轻量词库处理、可靠交付”这条链路做得透明、可控。

## 功能

- `Option + Space` 开始或结束听写，快捷键可修改
- 切换应用不中断，悬浮窗实时预览识别文字
- 胶囊显示实际录音设备。空闲时右键单击 Dock 里的 JackVoice 图标，在「麦克风」中选择「自动（跟随系统）」或指定首选设备。选择只对 JackVoice 生效
- 右键单击 Dock 里的 JackVoice 图标，在「识别方式」中切换「自动」「仅本地」「仅云端」。选择与设置页同步，重启后保留。听写、整理终稿或重新转写期间暂停切换
- 首选麦克风离线或迟迟没有音频数据时，尝试系统默认及其他实体输入。备用设备只在本次使用，下一轮仍优先尝试原设备
- 识别结束后尝试粘贴到停止听写时的输入位置。无法安全粘贴时，胶囊提供重试和复制
- 自动添加标点默认开启；可选“自动整理口语”，默认关闭以忠实保留原话
- 热词可提高专有词识别率，替换词只在本地做确定性后处理
- 词库页的「云同步」可直接与 Android JackVoice 共用火山 TOS 里的 `glossary.json`；热词随后仍会投影到 ASR 热词表，替换词只在本地执行
- 待办事项：听写时开启置顶自动收入，也可手打，或按 `Command + Shift + M` 把剪贴板文字收进来
- 手机上从通知栏起头、也在通知栏说完的待办，会经 TOS 的 `memos.json` 自动汇入这里，来源标为「手机」；反向勾完成、删除只在本机生效
- 主窗口「待办」栏目用于查看、搜索和批量复制；托盘图标随时速记。完成的条目折叠归档保留，不会自动清除
- 本机词库和待办事项可通过 MCP 提供给本地 Agent；只读，不暴露历史、录音或 API Key
- 本地历史支持复制、转为待办、播放、定位文件和逐条删除；可从记录悬停操作区或详情页将完整听写文字存为一条待办
- 每次听写都会优先生成本地 WAV，网络或识别失败不影响录音保存
- 识别失败后可用本地录音重转。符合条件的云端失败记录会自动重试，本地录音不会自动补传
- 录音不会自动到期或删除，可从听写详情定位对应文件
- macOS 可选在听写录音期间临时静音系统输出，停止录音后自动恢复
- 豆包使用用户自己的 API Key。Apple 芯片 Mac 可选用有道 R2T2 离线听写，无需 API Key

> 当前经过完整人工验证的是 macOS 12 及以上版本。Windows 共用大部分 Rust/前端核心，但仍处于实验支持阶段，欢迎测试与贡献。

## 隐私与数据

JackVoice 不托管转写服务。使用豆包时，麦克风音频会通过加密连接发送给用户自行配置的火山引擎豆包语音识别服务；该服务如何处理数据受用户与服务商之间的协议约束。

- 正式版 API Key 存入操作系统凭据库；开发版存入权限受限的隔离凭据文件，二者均不写入共享的 `settings.json`
- 转写文本、词库和偏好设置保存在本机应用数据目录
- 本地录音永久保存在应用数据目录，JackVoice 不执行自动清理
- 历史中的单条删除只清理应用内索引；录音文件由用户在听写详情中定位后自行管理

完整说明见 [PRIVACY.md](PRIVACY.md)。参与开发时，仍建议在开源或提交日志前自行检查历史文件和旧备份中是否存在真实凭据。

## 快速开始

### 环境要求

- Node.js 20 或更高版本
- Rust 1.88 或更高版本
- macOS 12 或更高版本（当前主要支持平台）
- Apple 芯片 Mac 的原生离线引擎需要 Xcode 26、Swift 6.2 及 Metal Toolchain。用 `xcrun metal --version` 检查，缺少时执行 `xcodebuild -downloadComponent MetalToolchain`
- 构建 WebRTC 音频处理依赖所需的 Meson、Ninja 和 pkg-config

macOS 可执行：

```bash
brew install meson ninja pkg-config
npm ci
npm run dev
```

常用命令：

```bash
# 仅构建前端
npm run build

# 启动独立开发版（com.jackvoice.app.dev）
npm run dev

# 构建开发版 .app（本地临时签名）
npm run build:desktop:dev

# 构建本地签名 DMG；使用 Developer ID，但不提交 Apple 公证
npm run build:desktop

# 构建 GitHub Release 正式 DMG；强制 Developer ID 签名、Apple 公证和 Gatekeeper 验收
npm run build:desktop:release

# 运行构建脚本回归测试
npm test

# Rust 测试
cargo test --locked --manifest-path src-tauri/Cargo.toml

# Rust 格式与静态检查
cargo fmt --all --manifest-path src-tauri/Cargo.toml -- --check
cargo clippy --locked --all-targets --manifest-path src-tauri/Cargo.toml -- -D warnings
```

`npm run dev` 和桌面构建命令会固定使用项目内置的 Abseil；若检测到 WebRTC 曾使用 Homebrew Abseil 生成的不兼容缓存，启动脚本会只清理并重建该依赖。一般不再需要手动清理整个 Cargo target 目录。macOS 上这些命令都不把 Cargo 缓存留在仓库里：`npm run dev` 和 `npm run build:desktop:dev` 使用 `~/Library/Caches/JackVoice/dev-cargo-target`，Developer ID 构建使用 `~/Library/Caches/JackVoice/release-cargo-target`。这样仓库位于 iCloud 的“桌面”或“文稿”目录时，File Provider 既不会往签名产物上贴元数据，也不会把几十 GB 的构建缓存驱逐成 dataless 文件。直接跑 `cargo` 时，用 `CARGO_TARGET_DIR` 或仓库根目录的 `.cargo/config.toml`（`build.target-dir`）做同样的改道。

macOS Developer ID 构建不允许使用 ad-hoc 临时签名。`npm run build:desktop` 会自动选择钥匙串中唯一的 `Developer ID Application`；如果存在多个发布身份，必须显式指定完整证书名称：

```bash
export JACKVOICE_MACOS_SIGNING_IDENTITY="Developer ID Application: Example Studio (ABCDEFGHIJ)"
npm run build:desktop
```

`npm run build:desktop` 只生成 Developer ID 签名、尚未公证的本地 QA 包，并会主动忽略环境中可能残留的 Apple 公证凭据。构建结束后会检查 `com.jackvoice.app`、Team ID、Developer ID 签名链、CodeResources 和 Designated Requirement；该包不能作为 GitHub Release 正式分发。

`npm run build:desktop:release` 才是正式交付命令。它要求完整的 Apple 公证凭据，在 Tauri 生成并签名最终 DMG 后，通过 `notarytool` 提交该 DMG 并等待 Apple 返回 `Accepted`，再执行 ticket stapling、`stapler validate` 与 Gatekeeper 验收；任一步失败都不会生成 `delivery`。验收通过后，脚本才会在 `bundle/dmg/delivery` 生成带构建标识和最终 DMG 内容哈希的唯一文件名，并同时生成 `.sha256` 与包含公证 Submission ID 的 `.json` 清单。只应分发 `delivery` 目录中的 DMG。

如需让 CI 使用自己的可追溯构建号，可显式设置 `JACKVOICE_BUILD_ID`；该值会同时进入交付文件名、清单和应用“关于”页：

```bash
export JACKVOICE_BUILD_ID="20260811T073045123Z"
npm run build:desktop:release
```

稳定的 Developer ID 与固定 Bundle ID 共同构成 macOS TCC 权限身份，因此首发后的正常升级可以继续沿用麦克风和辅助功能授权。

若绕过 npm 脚本直接执行 Cargo 并再次混入了系统 Abseil，可手动只清理对应依赖后重试：

```bash
cargo clean --manifest-path src-tauri/Cargo.toml -p webrtc-audio-processing-sys
npm run dev
```

### 离线听写

Apple 芯片 Mac 运行 macOS 15 或更高版本时，在「设置 → 识别」下载有道 R2T2 和 Silero VAD。下载约 2.48 GB，分块合并期间建议预留 5 GB。可暂停并续传，文件全部通过 SHA-256 校验后才会启用。出发前点击「验证」可检查权重并加载一次本机引擎。模型由 Hugging Face 提供，使用前请阅读[有道模型许可](https://github.com/netease-youdao/Confucius4-R2T2/blob/master/MODEL_LICENSE_zh)。

在「设置 → 识别 → 识别方式」选择「自动」后，可以在「优先使用」中选择本地或云端。切换到其他模式再切回，或重启应用，都会保留偏好。Dock 菜单也会显示自动模式的偏好。

- **自动 · 本地优先（默认）** 优先使用离线模型。电脑持续繁忙且网络与豆包配置可用时，新一轮听写会选择豆包。未安装模型时仍可使用已配置的豆包。
- **自动 · 云端优先** 每次联网且已配置豆包时都重新尝试云端，不检测电脑负载。断网或未配置豆包时直接使用已安装的离线模型。
- **仅本地** 录音和重转都由本机处理。该模式下生成的历史录音在切回其他模式后也不会交给豆包。
- **仅云端** 使用原有的豆包通道。失败时保留 WAV，等待云端补转。受本地保护的历史录音仍需切回本地或自动模式重转。

自动模式下，豆包连接失败、识别中断或生成终稿失败时，已安装的离线模型会接管本轮录音。已经发送的音频无法撤回。只有「本地优先」会在云端出错后的 60 秒内暂停因负载切换到云端。两个通道都不可用时保留录音。

仅在「自动 · 本地优先」且两种通道均已配置时，应用每秒在后台读取一次整机负载。最近 4 次采样中至少 3 次（含最近一次）GPU 使用率达到 80% 或 CPU 使用率达到 90%，或系统报告内存压力警告或严重压力时，可选用云端。缺少有效的负载数据时优先本地。

云端优先且本地可以接管时，连接最多等 5 秒。短句结束时连接尚未完成，会在录音保存后给原连接最多 1.5 秒，仍受总连接时限约束。检测到说话但云端一直没有响应时，等待约 10 秒再转到本地。停止后的云端收尾最多等待 6.5 秒，明确报错时直接切换。

每次开录时决定通道。自动模式下，重新转写历史录音也会遵循当前偏好。本地开始或由本地接管的录音始终只在本机重转。胶囊显示实际识别通道和切换原因。听写详情的「记录信息」分开显示通道选择与文字插入状态。

本地识别时，胶囊会边录边显示文字。停止听写后，引擎会结合完整语音生成终稿，再一次性写入目标位置。预览与终稿的用字和标点可能略有不同。

离线识别以普通话为主，支持英文术语，使用最近的听写和本机词库筛选候选词。自动整理口语、停顿断句仅适用于豆包。空闲 3 分钟后推理子进程退出。模型位于共享数据目录的 `models/r2t2-8bit-2d6d997c`，卸载模型可在退出应用后删除该子目录。

开发和打包使用项目的 npm 命令，自动编译 Swift 和对应 Metal 着色器，随应用分发助手与第三方声明，不内嵌模型。构建时通过 SwiftPM 获取锁定依赖。直接运行 Cargo 不会自动打包本地引擎；其他平台仍使用原有云端和录音功能。

### 配置豆包语音（可选）

1. 在火山引擎豆包语音控制台创建应用并开通流式语音识别。
2. 在首次引导或 JackVoice“设置 → 识别”中填写 API Key，然后点击“验证并保存”。配置成功后，普通界面只显示验证状态；需要时可点击“更换 API Key”。

普通界面会自动使用小时版识别资源，并隐藏服务商内部参数。源码二次开发需要切换并发版或接入云端热词表时，可在应用退出后修改共享 `settings.json` 中的 `volcResourceId` 与 `volcBoostingTableId`；默认资源为 `volc.seedasr.sauc.duration`，并发版为 `volc.seedasr.sauc.concurrent`。

开发版不会读取正式版系统凭据。在开发版界面中填写一次并通过连接测试后，会保存到开发版状态目录中的 `dev-credentials.json` 私有文件（macOS/Linux 权限为 `0600`）。这样源码重编译后不会因 Debug 签名变化而丢失 Key，日常运行通常无需设置环境变量。`JACKVOICE_VOLC_API_KEY` 只用于 CI、临时联调或显式覆盖：

```bash
export JACKVOICE_VOLC_API_KEY="你的开发用 API Key"
npm run dev
```

早期开发版若曾把密钥保存在 Keychain，新版会尽力自动迁移；旧条目无法读取时，在设置中重新填写一次即可。凭据读取失败只会显示可恢复提示，不会阻止应用启动。

界面会区分“未配置”“已配置、待验证”“验证通过”“验证失败”和“凭据不可用”。首次使用且尚未填写 API Key 时只显示“未配置”，不会提示迁移或升级。保存操作会先连接真实服务验证，再写入系统凭据库，只有两步都成功才显示“验证通过”。

端到端探针同样只读取该环境变量，不会访问正式版凭据或数据。开发期可使用 16 kHz、单声道、16 bit PCM：

```bash
cd src-tauri
cargo run --example volc_probe -- /path/to/sample.pcm
cargo run --example volc_probe -- /path/to/sample.pcm "OpenClaw,Broll"
```

## 本地数据位置

正式版和开发版共用业务数据目录：

```text
共享业务数据：~/Library/Application Support/com.jackvoice.shared
正式版客户端状态：~/Library/Application Support/com.jackvoice.app
开发版客户端状态：~/Library/Application Support/com.jackvoice.app.dev
```

两版会看到并修改同一份历史、录音、词库和非秘密识别设置。API Key 仍按正式版/开发版隔离：正式版使用系统凭据库，开发版使用私有本地文件；引导完成状态、开机启动和悬浮窗位置等客户端状态也分别保存。

由于业务文件会被写入，为避免两个进程并发修改造成数据冲突，正式版和开发版不能同时运行。任意一版首次启动新版时，都会尝试把旧业务数据从 `~/Library/Application Support/com.jackvoice.app` 迁移到共享目录。

## Agent 接口

本地 Agent 可以读取同一份热词、替换词和待办事项，不必打开 JackVoice 窗口。构建 `jackvoice-mcp`、注册 MCP 和安装 Skill 的说明见 [agent/README.md](agent/README.md)。当前只读，不会改词库或待办。

## macOS 权限

首次使用可能需要授予：

- 麦克风：采集听写音频
- 辅助功能：判断焦点并模拟粘贴
- 输入监控或相关权限：注册全局快捷键，具体取决于系统版本

macOS 上，JackVoice 只发一次粘贴按键。检测到临时剪贴板被读取后，立即检查光标和字符数，尽量在你按回车发送、输入框清空前确认插入。编辑器更新较慢时会短暂复查。可以在听写详情的「记录信息」中查看结果。

- **已插入** 表示检测到了与这段文字相符的光标移动或字符数变化。
- **已发送粘贴** 表示粘贴按键发出后检测到剪贴板读取，前台应用保持不变，但编辑器没有提供可靠的文字变化信息。Antigravity 等聊天编辑器发送后可能立即清空输入框，这时胶囊也会自动收起。这个状态无法保证文字已经写入，如有遗漏，可以从听写记录中复制。
- **未确认插入** 表示缺少可靠的粘贴信号，例如未检测到可用的输入位置、粘贴按键没有发出或未检测到剪贴板读取。胶囊保留「重试」和「复制」。重试前请先检查输入框，避免重复插入。

上一轮仍在收尾时可以立即开始新一轮。上一条未确认插入的文字会在胶囊空闲后呈现，等待手动处理。终稿为空时保留已有预览，供核对或复制。

### 复测首次启动流程

开发或发布前，不必手工删除整份业务数据。先完全退出正在运行的 JackVoice，再执行：

```bash
# 构建独立开发版 .app，重置开发版 Onboarding 与全部 macOS TCC 权限，然后打开
# 保留 API Key、历史、录音、词库和识别设置
npm run qa:first-run:dev

# 模拟连 API Key 都不存在的新用户；原开发版凭据会先备份再移走
npm run qa:first-run:dev:fresh
```

只重置状态而不构建、不打开应用时，可以使用：

```bash
npm run reset:first-run:dev
npm run reset:first-run:production
```

脚本会把原客户端状态备份到对应数据目录下的 `.first-run-backups`，不会触碰共享业务数据。正式版 API Key 位于系统凭据库，脚本不会删除；如需复测正式版的密钥录入，请先在应用设置中主动移除。

macOS QA 构建产物默认放在 `~/Library/Caches/JackVoice/qa-cargo-target`。这样即使源码仓库位于 iCloud 同步的“桌面”或“文稿”目录，File Provider 附加的 FinderInfo 也不会破坏开发版 `.app` 的本地签名；首次构建缓存会稍慢，之后会增量复用。

macOS 权限测试必须使用 `qa:first-run:dev` 打开的构建后 `.app`，期间不要再执行 `npm run dev`。后者直接运行 `~/Library/Caches/JackVoice/dev-cargo-target/debug/jackvoice` 裸二进制，它的临时代码签名哈希是另一套 TCC 身份：按 `com.jackvoice.app.dev` 重置的权限不会作用到这个裸进程，也不能代表用户下载、安装后的真实授权行为。

这套本机重置适合快速回归；发布前仍应在新的 macOS 用户账户或干净虚拟机中安装最终签名、公证的产物，完成一次真正无旧数据、无旧权限、无旧钥匙串条目的验收。

## 发布与签名

仓库不包含个人 Developer ID。开发构建使用本地临时签名；正式发布时，请通过开发机钥匙串或 CI 密钥配置 Tauri/macOS 签名与公证，不要把证书、私钥、Apple 密码或 API Token 提交到仓库。

本机正式发布优先使用 App Store Connect API Key：设置 `JACKVOICE_APPLE_TEAM_ID`、`APPLE_API_ISSUER`、`APPLE_API_KEY` 和 `APPLE_API_KEY_PATH` 后运行 `npm run build:desktop:release`。也可以改用 `APPLE_ID`、应用专用的 `APPLE_PASSWORD` 和 `APPLE_TEAM_ID`；此时 `APPLE_TEAM_ID` 必须与 `JACKVOICE_APPLE_TEAM_ID` 一致。两套公证凭据不能同时设置。

如果不希望每次手动 `export`，可在仓库根目录创建被 `*.local` 规则忽略的 `.jackvoice-release.local`，使用 JSON 保存上述四个 App Store Connect 标识和本机 `.p8` 路径。`build:desktop:release` 只在正式发布构建中读取该文件，显式环境变量优先；普通桌面构建和其他项目不会继承这些公证变量。私钥内容不得写入配置文件或仓库。

正式发布以开发机为准：`npm run build:desktop:release` 在 `bundle/dmg/delivery` 产出 DMG、`SHA256SUMS.txt` 和 `release-manifest.json`，再以这三项创建 GitHub Release，标签形如 `v8.17.15` 且与 `package.json` 版本一致。

GitHub Actions 的 `Release macOS` 工作流不再监听 tag，仅保留手动触发的备用入口，避免凭据未配置齐全时每次发版都留下一次失败运行。若要改用 CI 发布，需在受保护的 `release` Environment 配置变量 `JACKVOICE_APPLE_TEAM_ID`，以及 Secrets：`APPLE_CERTIFICATE`、`APPLE_CERTIFICATE_PASSWORD`、`APPLE_API_ISSUER`、`APPLE_API_KEY`、`APPLE_API_PRIVATE_KEY`，并限制可部署标签、启用人工批准。工作流在创建 Release 前会拒绝覆盖同名 Release，因此它与本机发布只能择一使用。正式发布凭据不得提供给 Pull Request 工作流。

开发版仍使用独立的 `com.jackvoice.app.dev` 和本地临时签名，不得作为正式版分发。正式安装包使用 `JackVoice-<版本>-macOS-Apple-Silicon.dmg` 形式的用户可读短名；构建标识和内容哈希保留在 `bundle/dmg/delivery/build-<构建标识>-<哈希>` 目录及 `release-manifest.json` 中，另附 `SHA256SUMS.txt`、完整第三方许可清单与对应源码版本。产物必须完成 Developer ID 签名、公证和干净机器安装验证。

发布前请完成 [OPEN_SOURCE_CHECKLIST.md](OPEN_SOURCE_CHECKLIST.md) 中的检查，尤其是凭据扫描、历史清理决策、第三方资产授权和品牌检索。

## 参与贡献

请先阅读 [CONTRIBUTING.md](CONTRIBUTING.md)、[SECURITY.md](SECURITY.md) 和 [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md)。

## 许可证

源代码按 [Apache License 2.0](LICENSE) 发布。项目名称与 Logo 的使用规则见 [TRADEMARKS.md](TRADEMARKS.md)；第三方组件仍受各自许可证约束，见 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)。
