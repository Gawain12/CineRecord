# 🎬 CineRecord

CineRecord 是一个本地优先的跨平台电影记录管理、评分同步与想看清单工具。

本项目由原 Python 版本全面重写为高性能 **Rust** 后端与本地 **SQLite** 存储，前端直接由单一独立编译的可执行二进制提供，**不需要 Python、Node.js 运行环境，也无需额外配置复杂的外部数据库服务**。

<div align="center">
  <img src="docs/images/app_demo_dual.webp" width="800" alt="CineRecord 运行流程演示">
  <p><i>运行流程演示：账户状态与全量/定时同步任务流（双语版）</i></p>
</div>

---

## 📸 界面预览

<div align="center">
  <img src="docs/images/dashboard_cn.png" width="800" alt="仪表盘预览">
  <p><i>仪表盘：账户连接状态与各平台观影概览</i></p>

  <br>

  <img src="docs/images/library_cn.png" width="800" alt="影片库预览">
  <p><i>影片数据中心：多平台观影数据聚合、去重及筛选查询</i></p>

  <br>

  <img src="docs/images/sync_cn.png" width="800" alt="同步任务预览">
  <p><i>数据同步：可视化任务差分比对、执行和实时日志控制台</i></p>

  <br>

  <img src="docs/images/wishlist_cn.png" width="800" alt="想看清单预览">
  <p><i>想看清单：聚合各源平台想看数据，支持比对媒体服务器找出未入库影片并一键检索</i></p>

  <br>

  <img src="docs/images/settings_cn.png" width="800" alt="设置页面预览">
  <p><i>设置与管理：多平台账户连接、媒体服务器及备份参数配置</i></p>
</div>

---

## ✨ 核心特性

### 🌐 平台支持矩阵

| 平台 | 看过/评分抓取 | 想看列表抓取 | 同步目标支持 | 认证与交互方式 |
| :--- | :---: | :---: | :---: | :--- |
| **🎬 豆瓣 (Douban)** | ✅ | ✅ | ✅ | Cookie 导入验证 / 授权绑定 |
| **⭐ IMDb** | ✅ | ✅ | ✅ | Cookie 登录验证 |
| **🎯 Trakt** | ✅ | ✅ | ✅ | 官方设备 OAuth 授权 / 评分与想看同步 |
| **🎬 TMDB** | ✅ | ✅ | ✅ | API Key + 用户 Session 验证 |
| **🎨 CinePersona** | ✅ | ✅ | ✅ | API Key 开放接口双向想看及看过同步 |
| **✉️ Letterboxd** | ✅ (导入) | ✅ (导入) | ⚠️ (导出) | 本地 diary.csv / watchlist.csv 导入导出 |
| **🎬 媒体服务器** | ✅ (比对) | — | — | Emby / Jellyfin / Plex API 集成与直达播放 |

### ⚡ 核心能力

* **🚀 极致轻量与高响应性**：打包后的二进制体积仅约 10MB，常驻内存占用极低（约 15MB），启动秒开。
* **📊 统一媒体库**：聚合各平台观影记录，基于 IMDb/TMDb ID 自动去重，提供类型、地区、评分及主创等丰富元数据。
* **📅 智能想看清单 (Wishlist)**：汇聚各平台想看条目，支持单站想看与跨平台查漏补缺，支持双向想看同步。
* **🔍 媒体服务器查重 & 库内直达播放**：深度集成 Emby、Jellyfin 和 Plex 媒体库，自动比对想看清单与本地媒体库，已入库条目可一键直达网页端播放。
* **🌐 多站点一键资源检索**：针对未入库影片，内置 KG、HDR、Tik、IN、HDB、OMG、BHD、ADE 等主流检索站点快捷跳转，智能支持 IMDb ID 与标题回退。
* **⚙️ 可视化任务调度**：内置定时任务调度器，支持配置每日/每周自动刷新和同步任务，配备 SSE 实时日志流。
* **🌍 中英双语与主题自适应**：全界面即时中英文无缝切换，提供深色与浅色双套高对比度精致 UI。
* **🔒 隐私与本地优先**：敏感凭据（Cookies、Tokens、API 密钥）仅保存在本地配置文件 `config/v2/config.toml` 中（明文，请妥善保管该文件），零遥测代码，数据完全归您所有。

---

## 🚀 快速开始

### 从源码运行

确保已安装 Rust 工具链（建议 Rust 1.75+）：

```bash
# 1. 克隆代码仓库
git clone https://github.com/Gawain12/CineRecord.git
cd CineRecord

# 2. 运行 Axum 后端服务
cargo run -p cinerecord-server
```

启动后在浏览器中打开：[http://127.0.0.1:18000](http://127.0.0.1:18000)。

### Docker 容器部署

如果您要在 NAS 或服务器上运行，推荐使用 Docker：

```bash
docker compose up -d --build
```
服务将在 `http://127.0.0.1:8000` 运行，配置和数据保存在宿主机的 `./config` 与 `./data` 目录，与原 Python 版相同。

> 🔐 部署到局域网 / 公网时，建议设置环境变量 `CINERECORD_PASSWORD`（可选 `CINERECORD_USERNAME`，默认 `cinerecord`）开启登录保护，否则任何能访问端口的人都能读取您的平台凭据。

---

## 📦 打包发布

CineRecord 提供了全自动的原生打包脚本，生成不依赖任何外部环境的独立桌面运行程序：

### 🍎 macOS
运行封装脚本，自动生成高分辨率 `.icns` 图标，编译 Release 二进制并打包为 DMG 磁盘镜像和 ZIP 文件：
```bash
./scripts/package_rust_macos.sh
```
* **输出路径**：`dist-rust/CineRecord.app` / `CineRecord-macOS-arm64.dmg`。
* 双击运行后应用在后台常驻，并自动打开浏览器。

### 🔌 Windows
在 PowerShell 下运行打包脚本，自动嵌入图标并生成独立 EXE 可执行文件：
```powershell
.\scripts\package_rust_windows.ps1
```
* **输出路径**：`dist-rust/CineRecord-Windows-x64.exe` 及 ZIP 发布包。

---

## ⚙️ 运行配置与环境变量

CineRecord 的默认配置文件、SQLite 数据库以及运行日志保存在系统标准路径：
* **macOS**: `~/Library/Application Support/CineRecord`
* **Windows**: `%APPDATA%\CineRecord`
* **Linux**: `$XDG_DATA_HOME/cinerecord` 或 `~/.local/share/cinerecord`

支持以下环境变量自定义服务行为：

| 环境变量 | 默认值 | 作用描述 |
| :--- | :--- | :--- |
| `CINERECORD_HOME` | 系统默认标准路径 | 重定向本地配置、SQLite 数据库及日志的根目录 |
| `CINERECORD_HOST` | `127.0.0.1` | 服务监听的 IP 地址 |
| `CINERECORD_PORT` | `18000`（Docker 为 `8000`） | 服务监听的端口号 |
| `CINERECORD_PORTABLE` | `false` | 若设为 `true`，数据直接存储在程序运行目录下，适合便携式 U 盘 |
| `RUST_LOG` | `info,tower_http=warn` | 控制控制台日志输出级别 |

---

## 🛡️ 同步安全防护机制

为了防止同步覆盖和脏数据破坏您的各平台原有电影库，CineRecord 实现了多重防护：
1. **多重比对差分**：同步预览默认利用本地高速数据库完成比对，在正式写入目标平台前，会**强制静默刷新**双方最新的云端数据，确保版本完全一致。
2. **只增不改保护**：同步模式默认使用 **「仅新增」** 机制，本地未评分的记录绝对不会覆盖目标平台已有的评分。
3. **排除 TV 剧集**：由于 TMDB、Letterboxd 和 CinePersona 对电视剧（TV Shows）的兼容与同步方式存在差异，同步任务将自动过滤普通电视剧集，仅保留电影和少部分 IMDb 单季迷你剧，避免导入杂乱。
4. **精细化控制**：支持在执行同步清单前，在前端预览卡片中人工全选、取消勾选任意条目，做到百分百所见即所得。

---

## ♻️ 从原 Python 版本升级

首次启动时会自动读取旧版数据，原文件不会被改动：
* **账号与 Cookie、登录密码**：来自 `config/config.json`。
* **影库与豆瓣想看**：来自 `data/` 下的 `*_ratings.csv`、`letterboxd_diary.csv` 和 `douban_*_wish.csv`。同一平台有多个账号的文件时，只导入配置里填写的那个账号。

**Docker** 沿用原来的端口 `8000` 与 `./config`、`./data` 目录，更新代码后重新运行 `docker compose up -d --build` 即可。**桌面版**会从旧程序所在的文件夹读取，请把新程序放在同一位置再打开。

⚠️ 定时任务的存储格式不同，需要在新版中重新添加。

旧版 Python 代码保存在 [`legacy`](https://github.com/Gawain12/CineRecord/tree/legacy) 分支，不再更新。

---

## 🔗 相关项目

- [RateYourDouban](https://rydb.gawyn.de)：输入豆瓣 ID，用 AI 生成观影口味报告。
- [RateMyCinema](https://ryc.gawyn.de)：Letterboxd / IMDb 版本。
- [CinePersona 影格](https://cinepersona.com)：长期保存观影记录、电影画像和影友匹配。

---

## 📜 License

[MIT License](./LICENSE)
