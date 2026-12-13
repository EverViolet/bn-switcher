<a id="en"></a>

# Battle.net Account Switcher

**English** | [简体中文](#zh-cn)

A lightweight Windows account switcher and multi-instance launcher for Blizzard Battle.net, featuring **one-click region switching** and **true cross-region multi-open** (run CN, KR/TW, US, and EU Battle.net clients side by side with passwordless auto-login). Distributed as a single standalone executable with no external runtime dependencies.

## Features

- **Cross-Region & Same-Region Multi-Open**: Run multiple independent Battle.net clients simultaneously—not only multiple accounts in the same region, but also **cross-region multi-open** (e.g., China CN + Asia KR/TW + Americas US + Europe EU logged in at the same time), individually or via one-click batch launch.
- **One-Click Region Switching**: Switch seamlessly across **China (CN)**, **Asia (KR/TW)**, **Americas (US)**, and **Europe (EU)** without reinstalling Battle.net or manually editing configs.
- **Sign In Once, Saved Permanently**: Log in once per account and switch or multi-open with a single click thereafter. **No plaintext passwords are ever read or stored.**
- **Automatic BattleTag Naming**: Newly saved accounts automatically default to their BattleTag (`Name#1234`) when no custom nickname is entered.
- **Per-Region Isolated Game Directories (Switch & Multi-Open)**: Optionally keep separate game installation folders for each region (e.g., CN vs. KR/US/EU) under **Settings → 大区游戏目录**, preventing repeated cross-region patching during both one-click switching and simultaneous cross-region multi-open.
- **Running Client Controls**: View running Battle.net clients in real time with one-click window focus, individual close, or close-all controls.

## Download & Run

1. Go to the **Releases** page and download the latest `bnet-account-switcher.exe` (or the `.zip` archive).
2. Double-click `bnet-account-switcher.exe` to run (Windows 10 / 11 x64, portable, no installation required).

## Usage Guide

### 1. Saving Accounts

- **Import the currently signed-in account**: If you are already logged in to Battle.net (with "Keep me logged in" enabled), click **「导入当前账号」 (Import Current Account)** at the top bar to save it immediately.
- **Add a new account**:
  1. Click **「+ 添加新账号」 (+ Add Account)**, choose the target server region, and optionally enter a custom nickname (leave blank to automatically use your BattleTag `Name#1234`).
  2. Click **「启动战网并自动捕获」 (Launch & Auto-Capture)** and sign in normally in the Battle.net window (make sure automatic login stays enabled).
  3. Once signed in, the account is automatically saved; you can also click **「立即捕获」 (Capture Now)** in the top banner.

### 2. Switching & Multi-Open

- **One-Click Switch**: Click **「一键切换」 (Switch)** on an account card to close the current Battle.net client and log straight into the selected account and region.
- **Multi-Open a Single Account**: Click **「多开」 (Multi-Open)** on any other account card to keep existing Battle.net windows running and open a new logged-in client (works for both same-region and cross-region accounts).
- **Batch Multi-Open**: Check multiple account cards on the left and click **「一键批量多开」 (Batch Multi-Open)** to launch all selected accounts sequentially.
- **Managing Running Windows**: Use **「聚焦」 (Focus)** and **「关闭」 (Close)** under each active account card, or **「关闭全部战网」 (Close All)** in the top bar.
- **Separate Game Folders per Region (Optional)**: Open **Settings → 「大区游戏目录」** and enable per-region game directory isolation. Set each region's game folder in the dialog (or locate/install inside that region's Battle.net); both one-click switching and simultaneous cross-region multi-open will keep each region's game files completely independent without re-downloading region patches.

### 3. Command-Line Usage (Optional)

```powershell
# Show current Battle.net status
.\bnet-account-switcher.exe --status

# List saved accounts
.\bnet-account-switcher.exe --list

# Import the currently logged-in Battle.net account
.\bnet-account-switcher.exe --import "Main CN" CN

# Switch to an account (by display name, account name, or ID prefix)
.\bnet-account-switcher.exe --switch "Main CN"

# Multi-open multiple accounts (same region or cross-region)
.\bnet-account-switcher.exe --multi "Main CN" "Asia Alt"
```

### 4. Data Location & Notes

- **Local Data**: Saved at `%APPDATA%\BnetAccountSwitcher\vault.json` (accessible via Settings → Open Data Folder).
- **Moving to a New PC**: For OS security reasons, saved credentials are bound to the current PC and Windows user account. On a new computer, sign in once per account to save them locally.
- **Matching Privileges**: If you normally run Battle.net as Administrator, run this tool as Administrator as well; standard user privileges work otherwise.
- **Expired Sessions**: If Blizzard expires a session after long inactivity, click **「更多 → 重新登录更新令牌」** on the account card to refresh it.

## Building from Source

### Prerequisites

- Windows 10 / 11 (x64)
- [Rust toolchain](https://rustup.rs/) (`stable`, `x86_64-pc-windows-msvc`) and Visual Studio C++ Build Tools

### Build Commands

```powershell
# Run unit tests
cargo test

# Recommended: build a standalone release executable (static CRT, clean paths)
.\build-release.ps1

# Or build directly with Cargo
cargo build --release
```

The output binary is generated at `target\release\bnet-account-switcher.exe`.

### Publishing a Release (GitHub Actions)

This repository includes an automated release workflow (`.github/workflows/release.yml`). Pushing a tag starting with `v` runs tests, builds the standalone Windows binary, and publishes a GitHub Release automatically:

```powershell
git tag v0.1.0
git push origin v0.1.0
```

## Disclaimer

This is an independent open-source utility and is not affiliated with or endorsed by Blizzard Entertainment. Use it only to manage accounts you legitimately own, in accordance with Blizzard's Terms of Service.

## License

Released under the [MIT License](LICENSE).

---

<a id="zh-cn"></a>

# 暴雪战网账号切换器 (Battle.net Account Switcher)

[English](#en) | **简体中文**

一款轻量级的 Windows 暴雪战网账号切换与多开工具，主打**一键切换大区**与**跨服务器免密多开**（可同时运行国服 CN、亚服 KR/TW、美服 US、欧服 EU 多个独立战网客户端）。无需安装额外运行库，单文件开箱即用。

## 主要功能

- **支持跨服务器与同服务器多开**：不仅支持同一大区多开多个账号，更支持**跨大区同时多开**（例如同时登录国服 + 亚服 / 美服 / 欧服多个独立战网窗口），支持单账号多开与勾选一键批量多开。
- **多服一键切换**：支持 **中国 (CN)**、**亚洲 (KR/TW)**、**美洲 (US)**、**欧洲 (EU)** 之间快速切换，无需重装客户端或手动改配置。
- **一次登录，永久保存**：任意账号仅需正常登录一次即可长期保存登录状态，后续免输入账号密码一键切换或多开。本工具**不读取、不存储任何明文密码**。
- **自动战网 ID 命名**：未手动填写备注名时，自动读取并默认以战网 ID（如 `Name#1234`）命名账号。
- **分大区独立游戏目录（切服与跨区多开免重下）**：可在 **「设置 → 大区游戏目录」** 中启用按大区隔离游戏目录，为国服与外服分别保存独立的游戏安装路径，无论一键切服还是跨服同时多开都不会互相触发反复覆盖更新。
- **运行状态管理**：实时显示已打开的战网客户端，支持一键聚焦窗口、单个关闭或全部关闭。

## 下载与运行

1. 前往本仓库的 **Releases** 页面，下载最新的 `bnet-account-switcher.exe`（或 `.zip` 压缩包）。
2. 双击 `bnet-account-switcher.exe` 即可运行（支持 Windows 10 / 11 64 位，免安装）。

## 使用指南

### 1. 保存账号

- **导入当前已登录账号**：如果你已经在战网客户端登录了账号（且勾选了自动保持登录），点击切换器顶部 **「导入当前账号」** 即可直接保存。
- **添加新账号**：
  1. 点击顶部 **「+ 添加新账号」**，选择该账号所属的大服务器并填写备注名（可选，留空自动使用战网 ID，如 `Name#1234`）。
  2. 点击 **「启动战网并自动捕获」**，在弹出的战网窗口中正常完成一次登录（请确保保持自动登录开启）。
  3. 登录成功后，切换器会自动保存该账号；也可在顶部提示条点击 **「立即捕获」**。

### 2. 切换与多开

- **一键切换**：点击账号卡片上的 **「一键切换」**，会自动关闭当前战网并直接登录到目标账号与对应大区。
- **单个多开**：在已有战网运行时，点击任意其他账号的 **「多开」**，会保留现有窗口并直接免密打开一个新的战网客户端（同服、跨服均可）。
- **批量多开**：勾选多个账号卡片左侧的复选框，点击上方 **「一键批量多开」** 即可按顺序自动拉起全部所选账号。
- **管理运行中的窗口**：正在运行的账号卡片下方提供 **「聚焦」** 和 **「关闭」** 按钮，顶部提供 **「关闭全部战网」** 按钮。
- **按大区使用不同游戏目录（可选）**：打开 **「设置 → 大区游戏目录」** 并勾选启用，为各大区分别设置独立游戏路径（或在该区战网中直接安装 /「定位游戏」）；开启后无论是切换大区还是同时跨服多开，各大区都会使用各自的游戏目录，不会反复重新下载区域补丁。

### 3. 命令行模式（可选）

除图形界面外，也支持在终端中通过参数调用：

```powershell
# 查看当前战网状态
.\bnet-account-switcher.exe --status

# 列出已保存账号
.\bnet-account-switcher.exe --list

# 导入当前已登录战网账号
.\bnet-account-switcher.exe --import "国服主号" CN

# 一键切换至指定账号（支持备注名或 ID 前缀）
.\bnet-account-switcher.exe --switch "国服主号"

# 批量多开指定账号（支持同服与跨服）
.\bnet-account-switcher.exe --multi "国服主号" "亚服小号"
```

### 4. 数据位置与注意事项

- **本地数据目录**：`%APPDATA%\BnetAccountSwitcher\vault.json`（可在软件「设置 → 打开数据目录」中快速打开）。
- **更换电脑**：出于系统安全机制，保存的登录凭据仅在当前电脑与当前 Windows 用户下有效；迁移到新电脑时，各账号首次登录一次即可重新保存。
- **权限一致**：如果平时以「管理员身份」运行战网客户端，请同样以管理员身份运行本工具；普通权限运行战网则无需提权。
- **凭据过期**：若长时间未登录导致暴雪服务器端会话过期，点击该账号卡片右侧 **「更多 → 重新登录更新令牌」** 即可刷新。

## 从源码编译

### 环境要求

- Windows 10 / 11 (x64)
- [Rust 工具链](https://rustup.rs/)（stable，`x86_64-pc-windows-msvc`）与 Visual Studio C++ 生成工具

### 编译命令

```powershell
# 运行单元测试
cargo test

# 推荐：一键编译独立单文件 Release（自动静态链接运行库并清理构建路径）
.\build-release.ps1

# 或直接使用 Cargo 编译
cargo build --release
```

编译完成的可执行文件位于 `target\release\bnet-account-switcher.exe`。

### 发布新版本（GitHub Actions）

仓库已内置自动构建与发布工作流（`.github/workflows/release.yml`）。推送以 `v` 开头的版本标签后会自动运行测试、编译独立单文件并发布到 GitHub Releases：

```powershell
git tag v0.1.0
git push origin v0.1.0
```

## 免责声明

本项目为开源辅助工具，与暴雪娱乐（Blizzard Entertainment）无任何关联。工具仅用于方便管理个人合法拥有的战网账号切换与多开，请遵守暴雪相关服务条款。

## 开源协议

本项目基于 [MIT License](LICENSE) 开源。


