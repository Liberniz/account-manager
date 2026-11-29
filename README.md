# 叠号（Multi-Agent Account Manager）

[![LINUX DO](https://img.shields.io/badge/Community-LINUX%20DO-0064e0?style=flat-square)](https://linux.do/)

基于 Tauri 2 构建的 macOS（Apple Silicon）AI 助手多账号隔离与快速切换工具，安装后应用名称为 **叠号**。自 v0.2.0 起仅保留 macOS 版；v0.5.0 起新增 GLaDOS 服务；v0.9.0 起移除 TeleAgent。

## 支持服务与核心特性

| 服务 | 状态 | 说明 |
| --- | --- | --- |
| **Muse · Meta** | 已启用 | 独立会话隔离、邮箱识别、额度明细同步 |
| **GLaDOS** | 已启用 | 粘贴整行 Cookie 免登录添加（五站点可选、添加前接口验活）、剩余天数/到期日与积分/连签显示、签到在控制台内完成 |
| **自定义服务** | 已启用 | 服务栏「＋」自填任意 https 网址添加，之后可像内置服务一样加隔离账号网页登录（仅限有网页版的站点） |

- **原生级多账号隔离**：每个账号使用独立 UUID 的 `WKWebsiteDataStore`，Cookie 与本地存储互不干扰。
- **代理设置（仅 macOS）**：左侧栏底部「代理」可设置 `http://` / `socks5://` 代理（如 `http://127.0.0.1:7890`，需带端口，暂不支持账号密码），账号页面、登录弹窗与应用内更新均经此代理；保存后已打开的账号视图会关闭，重新打开账号时生效，清空并保存即关闭代理。需要 macOS 14.0+。
- **快捷切号**：支持 `⌘1~9` 以及 `⌘↑`/`⌘↓`/`⌘[`/`⌘]` 快速切换账号。
- **应用内检查更新**：支持在客户端内检查 GitHub Releases 最新版本、带进度条下载、`SHA-256` 校验及覆盖更新。
- **待处理队列**（v0.8.0）：左侧栏顶部跨服务聚合「等审批 / 已完成 / 登录过期」的账号，一眼看清谁在等你；等审批的条目直接带上待批的操作内容，点一条直达处理。
- **全局聊天搜索 + 本地索引**（v0.7.0 / v0.8.0）：一键搜全部 Muse 账号的会话标题与预览，点结果直达对应账号的会话；各账号会话列表会顺路缓存为本地索引（搜索时、额度静默同步时刷新），重复搜索瞬间出结果，搜索框下方还有跨账号「最近会话」列表。
- **命令面板**（v0.8.0）：`⌘K` 呼出，搜账号、搜会话、跳待处理、执行刷新额度 / 检查更新 / 测试通知，键盘全程不离手。
- **通知分级**（v0.8.0）：待审批、登录过期、额度耗尽即时通知（待审批通知正文带操作内容）；「已完成」通知改为攒批摘要（满 3 条或等满 45 分钟合并一条），夜间 23:00–08:00 只攒不发、早上自动补发。
- **多账号群聊协作**（v0.10.0）：左下角「群聊」打开协作面板，把多个 Muse 账号与外部 OpenAI 兼容 API 成员拉进同一个群聊；支持并行讨论、评审流、A2A 接力三种模式，`@成员名` 点名、`@全体` 问所有人，可设共享上下文；Muse 成员在各自账号里真实开新对话作答。
- **Cookie 导入登录**（v0.10.0）：新增 Muse 账号时可粘贴 Cookie 直接进入已登录状态（支持浏览器扩展导出的 JSON 数组、cookies.txt、F12 请求头 Cookie 整行；同时导入 muse.ai 与 meta.com 的 Cookie 时邮箱可自动识别）。
- **自定义服务**（v0.10.0）：服务栏「＋」添加任意 https 站点为新服务，独立隔离、多账号、网页登录；名下有账号时不可删服务。
- **登录态异常检测**（v0.10.0）：探针识别错误页/受限页后账号标红「状态异常」并进待处理队列，队列里一键「清理重登」（清隔离数据并重开登录）。
- **工具权限自动审批**（v0.10.0，默认关闭）：在「代理设置」里开启后，前台与后台保活账号的权限审批卡自动点击「允许一次」并通知告知；涉及删除、注销、退出登录、支付、改密等高危操作的卡片拦截不批。
- **深色模式**（v0.10.0）：界面随系统外观自动切换深色。
- **Space 白屏修复**（v0.10.0）：放行 Muse Space 预览域（metaaiusercontent / ecto1usercontent / meta-agents-apps.workers.dev 与 blob:null），Space 预览不再白屏。

---

## 界面预览

### macOS

<p align="center">
  <img src="docs/screenshots/macos-muse.png" alt="macOS Muse 多账号管理与额度同步" width="49%" />
</p>

---

## 下载与安装

前往 [GitHub Releases](https://github.com/Liberniz/account-manager/releases) 下载对应平台安装包：

| 平台 | 下载文件 | 架构 / 系统要求 |
| --- | --- | --- |
| macOS | `account-manager-macos-arm64.dmg` | Apple Silicon（macOS 14.0+） |

> `account-manager-macos-arm64.app.tar.gz` 仅用于应用内自动更新，首次安装请下载 `.dmg`。

### macOS 安装注意事项

1. **拖入应用程序目录**：打开 `account-manager-macos-arm64.dmg` 后，请务必将 `叠号.app` 拖入 `/Applications`（应用程序）文件夹再启动。切勿直接在 DMG 挂载镜像中运行，否则无法写入替换，应用内自动更新将改为打开解压目录提示手动替换。
2. **提示「“叠号”已损坏，无法打开」或「无法验证开发者」**：
   - 因未购买 Apple 付费开发者证书签名与公证（Notarization），macOS Gatekeeper 会对浏览器下载的应用附加隔离属性 `com.apple.quarantine`，从而触发「已损坏」拦截提示。
   - **解决方法一（推荐，终端移除隔离属性）**：

     ```bash
     xattr -rd com.apple.quarantine /Applications/叠号.app
     ```

     若提示权限不足，可使用：

     ```bash
     sudo xattr -rd com.apple.quarantine /Applications/叠号.app
     ```

   - **解决方法二（系统设置放行）**：先点击一次「取消」，随后打开「系统设置 → 隐私与安全性」，在页面底部找到被拦截提示并点击「仍要打开」。
   - 若直接打开 `.dmg` 也提示异常，可先在终端对 `.dmg` 执行一次 `xattr -d com.apple.quarantine ~/Downloads/account-manager-macos-arm64.dmg`。
3. **数据保留**：账号配置保存在 `~/Library/Application Support/com.ldjx.accountmanager/`，Web 登录态保存在系统 `WKWebsiteDataStore` 中。后续覆盖安装或应用内更新均不会丢失已登录账号。

---

## 应用内更新与发版

- **客户端检查更新**：点击左侧栏底部「更新」按钮，可检查最新版本并一键下载校验安装；启动后也会静默检查一次并展示红点提醒。
- **维护者发布新版本**：
  1. 同步更新 [package.json](package.json)、[src-tauri/Cargo.toml](src-tauri/Cargo.toml) 与 [src-tauri/tauri.conf.json](src-tauri/tauri.conf.json) 中的版本号。
  2. 提交并推送 `v*` 标签（GitHub Actions 将自动编译 macOS 安装包、生成 `latest.json` 并创建 Release）：

     ```bash
     git tag v0.1.1
     git push origin v0.1.1
     ```

---

## 本地开发

环境要求：Node.js 22+、Rust 1.85+，Android 构建需额外配置 Android SDK 与 NDK 26+。

```bash
npm ci
npm run tauri -- dev
npm run tauri -- build
```

---

## 版本历史

- **v0.10.2**：修待机唤醒后崩溃一次——崩溃报告证实死于 Network.framework 的 networkd settings 通知回调递归锁（唤醒时网络配置变化触发、属系统框架层问题，应用线程当时全部空闲）；启动时预热 NWPathMonitor 把隐式网络上下文的懒初始化提前消费，并给静默同步加唤醒防抖（检测到墙钟跳变先等 20 秒再同步）。
- **v0.10.1**：修通知只进通知中心不弹横幅、无声音——新式通道在本应用上会被系统静默收纳，投递改走旧式通道优先（前台也弹横幅、带默认提示音）；群聊「保存设置」加可见反馈（保存中/已保存/失败红字报错），且发送消息前自动保存当前设置。
- **v0.10.0**：搬运上游路线六项并自研一项——多账号群聊协作（Muse 账号 + 外部 API 成员、并行/评审/接力三模式、@点名、共享上下文）、Cookie 导入登录、自定义服务、深色模式、登录态异常检测 + 一键清理重登、Muse Space 白屏修复；工具权限自动审批做成开关（默认关、高危拦截）。
- **v0.9.1**：撤下 v0.9.0 短暂加回的 Cue——经核查 Cue 没有网页版控制台（官网只有 App 下载入口，浏览器仅作 OAuth 跳板），无法在叠号内使用；存量 Cue 账号启动时自动跳过。若以后 Cue 开放网页控制台可再加回。
- **v0.9.0**：移除 TeleAgent（存量 TeleAgent 账号会在启动时自动跳过，不影响其他账号）；曾短暂加回 Cue · Manus（见 v0.9.1 说明）。
- **v0.8.0**：待处理队列（跨服务聚合等审批/已完成/登录过期，审批条目带操作内容）、会话本地索引与最近会话、⌘K 命令面板、通知分级（完成攒摘要、夜间安静）。
- **v0.7.0**：全局聊天搜索（逐账号现拉会话列表匹配，点结果直达）。
- **v0.6.x**：系统通知链路修复与加固（授权状态、旧式通知通道兜底、重复通知去堆叠），左下角「通知」面板。
- **v0.5.0 / v0.6.0**：GLaDOS 服务接入；视图保活 TTL 与按服务分池、保活上限自定义。
- **v0.4.0**：TeleAgent 服务接入（operationToken 添加、积分/签到状态）。

---

## 社区与开源协议

本项目已加入并致谢 [LINUX DO](https://linux.do/) 开源社区。

本项目基于 [Apache-2.0](LICENSE) 协议开源。
