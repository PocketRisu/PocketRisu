<p align="center">
  <a href="../en/termux.md">English</a> | <a href="../ko/termux.md">한국어</a> | <a href="../de/termux.md">Deutsch</a> | <strong>简体中文</strong> | <a href="../es/termux.md">Español</a> | <a href="../vi/termux.md">Tiếng Việt</a> | <a href="../zh-Hant/termux.md">繁體中文</a>
</p>

# Termux 安装指南

> 🌐 此指南由机器翻译生成。如需获取最准确的信息,请参阅 [English](../en/termux.md) 或 [한국어](../ko/termux.md) 版本。

本指南介绍如何通过 Termux 在 Android 手机上直接构建并运行 PocketRisu。预期使用方式是在同一台手机的浏览器中打开 `http://localhost:6001`。

- [1. 准备工作](#1-准备工作) — Termux 与系统要求
- [2. 安装与构建](#2-安装与构建) — 单条命令完成
- [3. 运行与连接](#3-运行与连接) — 从手机浏览器打开
- [4. 保持运行](#4-保持运行) — 屏幕关闭时也保持运行
- [5. 更新](#5-更新) — 获取最新版本
- [6. 限制](#6-限制) — 在 Termux 上无法使用的功能


## 系统要求

| 项目         | 最低         | 推荐                    |
| ------------ | ------------ | ----------------------- |
| **Android**  | 7.0 (API 24) | 10 或更新版本           |
| **CPU**      | ARM64        | ARM64                   |
| **内存**     | 2 GB         | 4 GB 或以上             |
| **可用存储** | 2 GB         | 4 GB 或以上(含构建产物) |

GitHub Releases 提供 Android ARM64 预构建包。**Rust 服务器包**无需 Node.js 或编译即可运行；**Node 便携包**跳过前端打包，仅在首次启动时针对 Termux 的 `nodejs-lts` 编译一次 `better-sqlite3`。如选择从源码构建，大约需要 **10 至 40 分钟**，具体取决于手机性能。

### 预构建包（推荐）

从 [Releases 页面](https://github.com/PocketRisu/PocketRisu/releases)下载：

| 包 | 文件名 | 前置依赖 |
| --- | --- | --- |
| **Rust 服务器（推荐）** | `pocketrisu-server-vX.X.X-android-arm64.tar.gz` | 无（无需 Node/编译） |
| **Node 服务器** | `PocketRisu-vX.X.X-android-arm64.tar.gz` | `nodejs-lts`, `python`, `make`, `clang`（首次启动构建 `better-sqlite3`） |

解压后运行 `./start.sh`。Android/Termux 上自动更新与 `scripts/updater.cjs` 已禁用（避免误下载 glibc `linux-*` 包），请通过重新下载并解压新版本包进行手动更新（保留 `save/` 目录）。


---

## 1. 准备工作

### 安装 Termux

请从以下任一来源安装 Termux:

- **F-Droid(推荐)**: https://f-droid.org/packages/com.termux/
- **GitHub Releases**: https://github.com/termux/termux-app/releases
- **Google Play**: https://play.google.com/store/apps/details?id=com.termux&hl=zh-CN&pli=1


---

## 2. 安装与构建

打开 Termux 并执行以下单条命令:

```bash
pkg install -y git && \
  git clone https://github.com/PocketRisu/PocketRisu.git && \
  cd PocketRisu && \
  bash scripts/termux/build.sh
```

该命令将自动完成:

1. 安装 `git`
2. 克隆 PocketRisu 仓库
3. 安装构建依赖(`nodejs-lts`、`python`、`make`、`clang`、`pnpm` 等)
4. `pnpm install` — JavaScript 依赖及原生模块编译
5. `pnpm build` — 前端打包

构建完成后会显示:

```
Build OK. Start the server with:
  node server/node/server.cjs

Then open this address in the phone's own browser:
  http://localhost:6001
```


---

## 3. 运行与连接

从同一目录启动服务器:

```bash
node server/node/server.cjs
```

服务器启动日志出现后,在手机浏览器(Chrome、Firefox 等)中访问:

```
http://localhost:6001
```

PocketRisu UI 应当正常加载。浏览器自动将 `localhost` 视为安全上下文(secure context),因此剪贴板、`crypto.subtle` 等需要安全上下文的 API 均可正常工作。

使用 `Ctrl + C` 停止服务器。


---

## 4. 保持运行

为了在屏幕关闭或切换到其他应用时保持服务器运行,请启用 Termux 的唤醒锁:

```bash
termux-wake-lock
```

Termux 通知栏会显示唤醒锁指示,即使屏幕关闭服务器也会继续运行。

释放命令: `termux-wake-unlock`

> 内存压力下 Android 仍可能终止 Termux。为了长时间运行,请在手机的电池优化设置中将 Termux 排除在外。


---

## 5. 更新

先使用 `Ctrl + C` 停止正在运行的服务器,然后执行:

```bash
cd ~/PocketRisu && \
  git pull --ff-only && \
  GYP_DEFINES="android_ndk_path=''" pnpm install --frozen-lockfile && \
  NODE_OPTIONS="--max-old-space-size=2048" pnpm build
```

每一步只有在前一步成功后才会执行。一旦出错,命令会在该处停止,而不会在源码未更新的情况下重新构建旧版本。构建完成后,请使用 `node server/node/server.cjs` 重新启动服务器。

- `pnpm install` 会应用新版本中的依赖变更。每次更新都需要执行,没有变更时会立即完成。
- `GYP_DEFINES` 与构建脚本使用的 Termux 设置相同,重新编译 `better-sqlite3` 等原生模块时需要它。

### `git pull` 失败时

如果 `git pull` 因 `Your local changes to the following files would be overwritten by merge` 或 `Not possible to fast-forward` 而停止,请先使用以下命令将源码重置为最新版本,再重新执行上面的更新命令:

```bash
cd ~/PocketRisu && git fetch origin && git reset --hard origin/main
```

`save/` 和 `backups/` 文件夹不受 git 管理,因此聊天、角色和设置等数据会保留。但对源文件所做的修改(例如更改端口、通过 `pnpm add` 更改的依赖等)会被丢弃。


---

## 6. 限制

**Quick Tunnel(Cloudflare 自动隧道)在 Termux 上无法使用。** `cloudflared` 二进制文件与 Termux 的 DNS 和 TLS 环境不兼容。

PocketRisu 会自动检测 Termux 环境,在远程访问菜单中显示警告并隐藏启动按钮。


---

← [返回 README](../../i18n/README.cn.md)
