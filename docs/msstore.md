# Microsoft Store 提交指南（MSIX）

Swoop 以 MSIX 桌面桥（full-trust）包提交 Microsoft Store。Store 收到上传的 MSIX 后由微软
重新签名并托管，因此**提交前不需要（也不应该）自签名**。

## 背景：从 Win32(EXE) 应用迁移

旧产品若是以 EXE/MSI 安装包 URL 形式提交的 Win32 应用（如认证报告 10.2.9 被拒的场景），
不能在 Partner Center 里原地改成 MSIX。微软要求的迁移路径是：

1. 在 Partner Center 中删除（或改名释放）旧 Win32 应用占用的应用名；
2. 新建 MSIX 打包应用，重新保留同一个应用名（如 "Swoop Download Manager"）；
3. 在新应用的提交中上传 MSIX 包。

## 打包

使用装有 Windows SDK 和 MSVC Rust 工具链的 Windows 主机。在 `extension` 下运行 `npm ci`，并通过原有安全渠道准备 `dist.pem` 扩展签名密钥。

```powershell
pwsh -ExecutionPolicy Bypass -File scripts/package-msstore.ps1 -Profile release
```

产物：`target/packages/Swoop-<版本>-windows-<arch>-Store.msix`（未签名 + .sha256）。

可选参数：

| 参数 | 说明 |
| --- | --- |
| `-VersionOverride 0.7.1.0` | 四段版本号，每次上传必须严格递增 |
| `-PackageName` | 商店标识 Name，默认 `MufengDev.SwoopDownloadManager` |
| `-Publisher` | 发布者 CN，默认使用下方 Partner Center 标识 |
| `-PfxPath devcert.pfx` | 仅本地侧载测试用；**提交商店的包不要签名** |

## 首次提交前必须核对的两项标识

脚本默认值已是 Swoop Download Manager 在 Partner Center 的真实包标识，正常情况下无需
传参。如果将来换了商店保留名或发布者，按下述方式核对：

1. 在 Partner Center 打开应用的 **产品管理 → 产品标识（Product identity）** 页面；
2. 其中的 **Package/Identity/Name**（`MufengDev.SwoopDownloadManager`）对应 `-PackageName`；
3. 其中的 **Publisher**（`CN=A1AF5AE8-6831-460B-AA8A-8BD04BC2F9B0`）原样对应 `-Publisher`
   （含 `CN=` 前缀）。

当前标识：

| 项 | 值 |
| --- | --- |
| Package/Identity/Name | `MufengDev.SwoopDownloadManager` |
| Publisher | `CN=A1AF5AE8-6831-460B-AA8A-8BD04BC2F9B0` |
| PublisherDisplayName | `MufengDev` |
| DisplayName | `Swoop Download Manager`（必须与保留名一致，对应 `-DisplayName`） |

日常提交只需递增版本号：

```powershell
pwsh -File scripts/package-msstore.ps1 -VersionOverride 0.7.1.0
```

## 语言与商店页面

包清单声明了 8 种语言，覆盖商店中文/英文全部变体：

| 清单语言 | 对应的商店页面 |
| --- | --- |
| `zh-cn` | 中文(简体)(中国)、中文(中国)、中文(简体) |
| `zh-sg` | 中文(简体)(新加坡)、中文(新加坡) |
| `zh-hans` | 中文(简体) 通用 |
| `zh-tw` | 中文(繁体)(台湾)、中文(台湾)、中文(繁体) |
| `zh-hk` | 中文(繁体)(香港特别行政区)、中文(香港特别行政区) |
| `zh-mo` | 中文(澳门特别行政区)、中文(繁体)(澳门特别行政区) |
| `zh-hant` | 中文(繁体) 通用 |
| `en-us` | 英语(美国) |

**每声明一种语言，Partner Center 就要求完成该语言的商店页面**（描述为必填，截图为
可选但建议提供）。提交前确认「Store 一览」里上述语言没有「未完成」标记；中文页面之间
可以复用同一份文案。

## 提交

1. 在 Partner Center 打开 Swoop 产品并进入当次提交的 **包** 页面。上传新的 x64 `.msix`，核对新包适用的设备和版本。
2. 版本号不得与已上传过的重复或更低。修订认证失败的提交时，在提交备注中填写复测过的启动与下载步骤。
3. 商店托管后自动签名分发。云端认证会在提交后运行。

## 送审前验证

上传前可在本机跑 Windows App Certification Kit 预检：

```powershell
# 先用自签名 PFX 出一份可安装的包（仅测试用）
pwsh -File scripts/package-msstore.ps1 -VersionOverride 0.9.0.0 -PfxPath devcert.pfx -PfxPassword ...
# 安装开发证书（管理员、一次）：winapp cert install devcert.pfx 或 certlm.msc
$package = '.\target\packages\Swoop-0.9.0.0-windows-x64-Store.msix'
Add-AppxPackage -Path $package
appcert.exe test -apppackagepath (Resolve-Path -LiteralPath $package).Path -reportoutputpath "$PWD\swoop-wack.xml"
```

在干净的 Windows 11 x64 标准用户会话中，从开始菜单启动实际安装的 MSIX。确认主窗口出现，关闭欢迎页后添加并完成一条下载，再退出应用并重新启动。复测启动故障时，优先使用审核报告列出的系统版本。若启动失败，保留弹窗标题和错误码，并导出该时间点的 TWinUI、AppModel-Runtime、CodeIntegrity 和 Windows 应用程序事件。

MSIX 安装位置在 `Program Files\WindowsApps` 下。Swoop 的用户数据路径为
`%APPDATA%\com.muffin.swoop`，由 Windows 按 MSIX 的默认规则管理。

## 商店更新

商店版通过包渠道识别，启动时清除旧版保存的应用内自动检查开关，不访问站外更新源，
也不下载更新包或启动内部安装助手。设置页仅保留手动「检查更新」和商店入口。

手动检查使用 Windows `StoreContext.GetAppAndOptionalStorePackageUpdatesAsync`，
只查询当前包的可用更新。发现更新后显示「前往 Microsoft Store 更新」，跳转本应用
商品页，由商店负责下载和安装。断网、超时或身份错误会显示失败原因，不误报“已是最新”。
商店自身的自动更新设置仍由 Windows / Microsoft Store 管理。

该接口需要真实的商店包身份与授权；普通开发 exe 的单元测试覆盖渠道隔离和结果处理，
不能替代已签名商店包的在线更新验证。

## 登录启动与通知

打包进程写 `HKCU\…\Run` 不起作用：写入会被虚拟化到包的私有注册表，即使写到真实位置，
记下的也是带版本号、商店更新后就失效的 WindowsApps 路径。商店版因此改用清单里的
`windows.startupTask`（`TaskId="SwoopStartup"`，默认关闭）：设置页的「开机启动」在有包身份时
调用 `StartupTask.RequestEnableAsync` / `Disable` 并读取 `State`；用户在 Windows「启动应用」里
关掉或组织策略禁用时显示对应原因，不再写 Run 键。启动任务不带 `--background` 参数，程序用
`AppInstance.GetActivatedEventArgs` 识别「登录启动」激活并直接驻留托盘。

有包身份时系统通知使用包的 AUMID（`<PackageFamilyName>!Swoop`），不再在
`HKCU\Software\Classes\AppUserModelId` 下登记自己的标识。

以上只在本机用单元测试覆盖状态映射；启动任务的开关、登录后实际启动和通知来源显示
需要在已签名或侧载的 MSIX 中复核。

## 浏览器集成

- 打包必须有 Node.js / npm，构建失败或负载缺失即中止。包内包含 CRX、XPI、扩展信息、
  Chromium 已解压目录和 `swoop-channel.txt` 渠道标记。
- 商店版不申请 `unvirtualizedResources`，也不写包外注册表或目录：不登记 Edge 策略和
  Chromium 外部扩展，首次启动不自动安装，扩展状态显示为未知。
- 用户从「设置 → 集成」主动安装。Edge 打开官方扩展商店页，由用户确认安装。
- 其他浏览器打开扩展管理页，并将安装文件复制到「下载」的 `Swoop/BrowserExtension` 目录。
  Chrome 等通过开发者模式加载其中的 `swoop-extension` 文件夹。正式版 Firefox 需要 Mozilla 签名的 XPI。
- 扩展由浏览器管理。卸载时在对应浏览器的扩展管理页移除，导出的安装文件可从「下载」中清理；
  `swoop-cli browsers uninstall` 在商店版中只提示这一点。

## 内存验证

Windows 默认使用 OpenGL 渲染，避免空闲下载器同时初始化 Vulkan、DX12 及多套厂商驱动。
兼容性排查可设置 `SWOOP_RENDERER=wgpu`；wgpu 默认使用 DX12、低功耗显卡和节省内存的分配策略，
也可用 `WGPU_BACKEND` 显式覆盖后端。

主窗口隐藏且无下载、抓取、更新、独立弹窗等活动时，等待 5 秒后请求 Windows 回收一次
工作集。每段连续空闲期只做一次，不用定时清空制造低读数；下载结束后重新等待空闲再回收。
唤回窗口后按需恢复页面。
**工作集下降代表减少物理驻留，不代表所有提交内存已经释放。**

复测应同时记录任务管理器对应的私有工作集、总工作集和 Private Bytes，并分别覆盖
启动、进入托盘后 10/30/60 秒、唤回、开始下载和下载完成。测试使用独立 `SWOOP_DATA_DIR`；
不要结束用户正在运行的商店进程来腾出桥接端口。

2026-10-21 本机验证（MiB；独立数据目录、发布版、无可见窗口、浏览器桥接开启，
使用独立端口验证 `/ping`；剪贴板监听、通知及浮窗关闭，避免干扰正在使用的桌面）：

| 场景 | 私有工作集 | 总工作集 | Private Bytes |
| --- | ---: | ---: | ---: |
| 已安装商店 0.7.0，空闲 | 约 232 | 约 350 | 约 544 |
| 新发布版，后台 15 秒 | 2.32 | 6.91 | 81.98 |
| 新发布版，后台 60 秒 | 3.29 | 9.53 | 78.79 |
| 后台下载，约 1 MiB/s | 3.89 | 12.82 | 78.90 |
| 下载完成后空闲 | 2.83 | 8.73 | 78.91 |

后台下载使用本机 HTTP 服务提供的 16 MiB 固定内容，完成后核对大小及 SHA-256。
低于 20 MiB 的目标在这次托盘空闲工作集测试中达到；不是提交内存、所有显卡、
大任务列表或打开浮窗场景的保证。发布版按未注册的 exe 运行；商店身份、扩展写入
可见性及在线 Store 更新查询仍需在签名后的 MSIX 中复核。
