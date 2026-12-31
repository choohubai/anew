# anew

`anew` 是面向 Windows 和 macOS 的 Rust 项目。本分支提供本地 Agent 配置面板，正在验证第四步客户端接入。它不是旧版 GPT Switch 的安装包，也不会迁移旧版配置。

## 快速上手

安装最新版稳定 Rust 工具链及对应平台的原生构建工具：Windows 默认工具链需要 MSVC C++ Build Tools 和 Windows SDK，macOS 需要 Xcode Command Line Tools。

在项目根目录构建：

```powershell
cargo build --locked
```

启动面板：

```powershell
cargo run --locked -- panel
```

在浏览器打开终端打印的本机 URL。默认使用系统分配的端口；也可以在 `panel` 后指定端口。面板仅监听本机，终端按 Ctrl+C 停止。

在「供应商」页点击「添加供应商」，填写名称、Base URL 和 API 密钥，再点击「获取模型」。每个供应商可保存 16 把密钥、选择 64 个模型；上游目录每次最多返回 512 个模型。模型支持自动上下文（上游值优先，缺省 274K）和手动档位（274K、512K、1024K）。「自动压缩触发阈值」是上下文使用百分比（1–100），例如填 80 表示达到 80% 时触发；留空表示沿用客户端默认。本阶段只保存阈值，不应用到客户端。

在「Agent」页编辑 Claude Desktop 或 ChatGPT（Codex），按供应商分组勾选要注入的模型。每个 Agent 最多选 64 个模型；不同供应商的同名模型可分别选择。设置页不启动或注入客户端。

保存后配置会从本地文件重新读取；面板不显示保存路径。API 密钥只存系统凭据库，不写入 JSON。将配置复制或移动到另一个配置目录，或者打开仍使用旧版凭据引用的文件时，供应商和已选模型会保留，但需重新输入密钥并启用。不会读取或删除旧目录或旧版凭据。

没有可用凭据时不能启用：系统库中已不存在的密钥需要重新输入，暂时不可读的凭据会明确报错。读取旧版 `anew` 配置时，只保留已选模型的元数据；超出新版保存限制的选择不会自动删除，需在面板调整后再保存。供应商返回不完整目录时，未确认的已选模型会单列，不会被自动取消。供应商下架单个模型时，已有 Agent 引用会标为不可用，请在 Agent 页调整。编辑供应商时可选择「移除供应商」，确认后会一起清除该供应商的本地密钥和两个 Agent 对其模型的引用；没有剩余模型的 Agent 会禁用。Agent 页检测到选模变化时提示退出客户端；有可用配置时，使用 `anew launch` 重新启动以应用。

如果另一窗口先保存，面板会保留当前草稿。读取最新版后，可采用最新版，也可保留当前草稿、核对变化后手动保存。面板不会自动覆盖其他窗口的改动。

## 当前范围

- Claude Desktop 和 ChatGPT（Codex）只连接本机网关。网关按选中的模型转发到对应供应商，不直连、不切换供应商，也不做协议转换。
- 桌面 App 启动时开启网关，退出时关闭。左侧底部绿色表示已监听，并显示实际地址；红色表示未启动。浏览器模式 `anew panel` 不启动网关。
- 接入目标是 Claude Desktop 和 ChatGPT 桌面应用内的 Codex 标签页，不包括普通 ChatGPT 聊天、Work 或独立 Codex CLI。不提供自动发布。

## 安装包（测试版）

在目标系统构建后打包，输出位于 `dist/`。安装包只安装 `anew`、所需程序文件和许可证，不安装或启动 Claude Desktop、ChatGPT，不写入 Agent 配置、密钥或会话，也不修改 PATH。测试包不使用发布签名，不做 macOS 公证。

- **Windows x64**：当前用户 EXE 安装包，不需要管理员权限，仅支持原生 x64（AMD64）Windows。需要 MSVC Rust 工具链及 [NSIS 3](https://nsis.sourceforge.io/Download)；`-MakeNsis` 指向 `makensis.exe`。打包用的 MSVC 二进制静态链接 C 运行库。
- **macOS**：测试包的最低系统版本设为 macOS 12.3（系统 WebKit 15.4）。在原生 Apple Silicon 或 Intel 环境分别构建对应的 `.dmg`，用 Finder 将 `anew.app` 拖到「应用程序」。DMG 内不含 `.pkg`，无需安装程序或 `sudo`。

Windows（在项目根目录运行）：

```powershell
$env:RUSTFLAGS = '-C target-feature=+crt-static'
```

```powershell
cargo +stable-x86_64-pc-windows-msvc build --release --locked --features windows-settings --target x86_64-pc-windows-msvc --target-dir target/package-windows
if ($LASTEXITCODE -ne 0) { throw 'Cargo build failed.' }
$release = '.\target\package-windows\x86_64-pc-windows-msvc\release'
.\packaging\windows.ps1 -MakeNsis 'C:\Program Files (x86)\NSIS\makensis.exe' -Binary (Join-Path $release 'anew.exe') -SettingsBinary (Join-Path $release 'anew-settings.exe')
```

本地用 GNU 工具链打包时，还须用 `-WebViewLoader` 指定该构建使用的 x64 `WebView2Loader.dll`；MSVC 构建已静态链接加载器，不需要此参数。两者均使用系统 WebView2 Runtime。

macOS（仅在构建成功后打包）：

```bash
MACOSX_DEPLOYMENT_TARGET=12.3 cargo build --release --locked --features desktop-settings --target-dir target/package-macos && bash packaging/macos.sh target/package-macos/release/anew target/package-macos/release/anew-settings
```

[打包工作流](.github/workflows/package.yml)仅在手动触发时构建和保留测试产物，不发布 Release。GitHub 要求工作流先存在于远端默认分支；仅推送到开发分支不能首次触发。也可按上面的命令直接在 Mac 构建。两端实际安装和注入验收仍以[验收记录](docs/rewrite-plan.md)为准。

### 安装后使用和卸载

Windows 双击 `anew-<版本>-windows-x64-setup.exe`。第一页显示安装目录，默认是 `%LOCALAPPDATA%\Programs\anew`，可以直接编辑或点「浏览」选目录。完成后打开独立的 **anew 设置** 窗口；以后也可从「开始」菜单的 **anew Settings** 或安装目录的 `anew-settings.exe` 打开。此窗口使用系统 WebView2 Runtime，不会启动默认浏览器。测试版不自动升级或迁移旧 MSI；换装前若用过客户端注入，请先用旧版还原配置，再从 Windows 设置卸载旧版。仍可在 PowerShell 用原来的 CLI 手动启动面板服务（如果更改了安装目录，请使用实际路径）：

```powershell
& "$env:LOCALAPPDATA\Programs\anew\anew.exe" panel
```

macOS 打开 `anew-<版本>-macos-<架构>.dmg`，把 `anew.app` 拖到镜像内的 **Applications**，推出镜像，再从「应用程序」双击 **anew**。设置在系统 WebKit 窗口内打开，不启动终端或默认浏览器；关窗即停止面板服务。请勿直接从镜像中使用应用。`launch`、`restore` 和 `undo-import` 仍由 App 内的 CLI 执行：

```bash
/Applications/anew.app/Contents/MacOS/anew launch claude
```

Finder 不读取 `.zshrc` 等 Shell 启动文件。若 `XDG_CONFIG_HOME` 仅在终端里设置，从 Finder 打开的 anew 通常仍使用 `~/.config/anew`。要用默认配置，请在执行上述 CLI 命令时取消终端中的 `XDG_CONFIG_HOME`；要继续用自定义配置，请先退出 Finder 打开的 anew，再从设置了同一绝对路径 `XDG_CONFIG_HOME` 的终端打开设置窗口：

```bash
/Applications/anew.app/Contents/MacOS/anew-settings
```

两种路径的配置和系统凭据不会自动合并或迁移。

卸载前，如果曾注入到客户端，先按下文还原配置。客户端的凭据助手引用 `anew` 的绝对路径；直接移除程序不会撤销注入。

- Windows：在「设置 → 应用 → 已安装的应用」卸载 `anew`。
- macOS：退出 `anew`，将「应用程序」中的 `anew.app` 移到废纸篓。若另装过旧 `.pkg`，拖拽安装不会移除它；要卸载旧版，先用旧 CLI 还原，然后用[旧包卸载脚本](packaging/uninstall-macos.sh)和原 `.pkg` 核对并移除旧文件。

两端卸载均保留 Agent 配置、系统凭据和会话。

### 启动客户端时应用已选模型

面板保存并启用 Agent 配置，不写客户端文件。保持 `anew` 桌面 App 运行，确认左下角网关状态为绿色。完全退出目标客户端后，通过 `anew launch` 启动；只有已保存的地址上运行着当前配置的网关，且每个已选供应商恰好有一把可读密钥，才会写入客户端配置并发起启动。若在浏览器面板改过地址，请先到桌面 App 应用监听设置。客户端凭据助手只提供本地网关令牌，不提供上游密钥。网关未监听时客户端请求失败，不直连供应商。当前每个参与转发的供应商需配置恰好一把密钥；模型目录仍支持用多把密钥获取。网关监听地址改变后，请重新通过 `anew launch` 应用新地址。

**Claude Desktop**：使用 [Claude Desktop 的本地配置库](https://claude.com/docs/third-party/claude-desktop/configuration-format#where-claude-desktop-reads-configuration-on-a-device)。需要支持本地 3P 配置和凭据助手参数的版本，以及支持 Anthropic Messages 的上游。逐模型上下文选「自动」：上游明确报告 1,000,000 tokens 时启用原生 1M 模式，其余采用 Claude Desktop 自身的上下文规则，不等同于面板显示值。受管配置仍由客户端决定优先级，`anew` 不修改组织策略。

```powershell
cargo run --locked -- launch claude
```

启动后的历史接续由 Claude Desktop 原生导入器处理：在 **Settings → Import & export → Import…** 中选择历史并确认。原会话不变，不自动导入插件或其他数据。

**ChatGPT 桌面版 · Codex**：上游需支持 Responses API。启动前写入所选模型以及本地网关配置，第一个选中的模型成为默认模型。

- **Windows 商店版**：不设置 `ANEW_CHATGPT_EXE` 或 `ANEW_CODEX_HOME`，直接运行下方命令。先写桌面 Codex 实际使用的 `config.toml` 和模型目录，再按 `OpenAI.Codex_2p2nqsd0c76g0!App` 启动。目录取 Windows 用户或系统环境中设置的 `CODEX_HOME`，未设置时取 `%USERPROFILE%\.codex`；终端临时设置不会传给商店应用。该配置可能由其他 Codex 客户端共享。anew 不读取登录材料或修改普通 Chat / Work 数据；自定义供应商模式下，客户端可能暂时不显示这些账号视图。
- **隔离直启**：macOS 或显式指定 Windows 非商店版程序时，设置 `ANEW_CODEX_HOME` 为已存在的独立绝对目录，不可指向桌面 Codex 常用目录或 Agent 配置目录。启动器为子进程设置 `CODEX_HOME`、`CODEX_SQLITE_HOME` 和独立桌面用户数据目录；隔离配置不得另设 `sqlite_home`。

```powershell
cargo run --locked -- launch gpt
```

`--import` 仅用于隔离直启，并且只迁移明确指定 UUID 的、隔离库内已存在且未使用的 OpenAI 分页会话。它只改供应商标记，不改消息；商店版启动不迁移默认历史。续聊请求可能把历史发送给所配置的供应商。

**启动范围**：Windows 的官方 Claude Desktop MSIX（`Claude_pzs8sxrjxfjjc!Claude`，且包清单将 `Claude-3p` 排除在文件虚拟化之外）按应用身份启动，写入 `%LOCALAPPDATA%\Claude-3p`，不直接运行包内 EXE。非打包版 Claude Desktop 和非商店版 ChatGPT 分别使用绝对程序路径 `ANEW_CLAUDE_EXE` 和 `ANEW_CHATGPT_EXE`；macOS 默认从 `/Applications` 找对应应用，也可明确指定。尚未完成真实客户端的模型请求、安装渠道和历史接续验收。

完全退出客户端后，用 `anew restore claude` 或 `anew restore gpt` 还原。Codex 还原以启动时的目标目录为准；如果改过 Windows 的 `CODEX_HOME`，先设回应用时的值。隔离 Codex 已迁移历史时先用 `anew undo-import gpt`。从旧版直连切到网关前，也请先用旧版本撤销历史迁移并还原配置；已经采用本地网关后，供应商地址或密钥变更不改变 Codex 的网关身份。还原不改动使用自定义供应商新建的会话，也不删除 Claude 原生导入器已经复制的会话。客户端的受管策略如果限制供应商或模型目录，仍优先于 `anew` 写入的用户配置。

## 开发验证

```powershell
cargo fmt --check
```

```powershell
cargo test --locked
```

实施顺序与验收条件见[重写规划](docs/rewrite-plan.md)。本项目采用 [MIT 许可证](LICENSE)。
