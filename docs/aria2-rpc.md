# aria2 JSON-RPC 接入

Swoop 可以接收 Aria2 Explorer、网盘直链脚本等客户端发来的下载。在 **设置 → 集成 → aria2 JSON-RPC** 打开「启用兼容接口」，点击地址旁的复制按钮，将地址填入客户端的 RPC 地址栏。接口默认关闭，只监听本机 IPv4 回环地址。默认地址为 `http://127.0.0.1:16800/jsonrpc`，端口可在设置中修改。

客户端选择 **HTTP POST / JSON-RPC 2.0**。Swoop 接受本机脚本、同源请求和 Chrome / Firefox 扩展来源，拒绝来自普通跨域网页的请求。油猴等用户脚本应通过其扩展的跨域请求 API 发送。WebSocket、GET 和 XML-RPC 不在兼容范围内。

## 密钥与接收方式

可以先填写端口和密钥，再开启监听。设置中的「RPC 密钥」对应客户端的 `rpc-secret`，两边填写相同的原始密钥。脚本自行构造请求时，在每个方法的第一个参数传 `"token:密钥"`。留空时无需令牌，其他本机程序和允许的扩展也可以查询、控制下载。修改密钥或端口后立即生效。

「外部下载 → 接收方式」同时控制浏览器桥接与 RPC。选「直接下载」时，探测成功后返回任务 GID。选「弹出确认」时，Swoop 打开新建下载窗口，确认后才返回 GID，取消则返回错误。多次调用各自确认，同一链接也可以使用各自的请求头和保存位置。客户端的超时须覆盖探测与确认时间；超时较短的接管扩展宜选「直接下载」。

## 发送下载

下面的请求带有密钥，返回值 `result` 是 16 位十六进制 GID。将下载链接、密钥和来源页换为自己的值；未配置密钥时删除首个参数。

```sh
curl --json '{
  "jsonrpc": "2.0",
  "id": "download-1",
  "method": "aria2.addUri",
  "params": [
    "token:my-secret",
    ["https://example.com/files/report.pdf"],
    {"out": "report.pdf", "referer": "https://example.com/", "header": ["Accept: application/pdf"]}
  ]
}' http://127.0.0.1:16800/jsonrpc
```

| 方法 | 参数与结果 |
| --- | --- |
| `aria2.addUri` | `[uris, options?]`。从第一个 URI 下载一个文件，支持 HTTP、HTTPS、FTP、FTPS。每次调用返回一个 GID。 |
| `aria2.tellStatus` | `[gid, keys?]`。返回任务状态、字节数、速度、连接数和文件信息；可用 `keys` 选取字段。 |
| `aria2.tellActive` | `[keys?]`。列出探测中、下载中的任务。 |
| `aria2.tellWaiting` / `aria2.tellStopped` | `[offset, num, keys?]`。等待列表包括排队、暂停和等待同名处理的任务。停止列表包括完成、失败和由 RPC 移除的任务。偏移从 0 开始，-1 表示从末项向前取。 |
| `aria2.pause` / `aria2.unpause` | `[gid]`。暂停或继续任务，返回原 GID。等待同名处理时，先在 Swoop 中决定重命名、覆盖或跳过。 |
| `aria2.remove` | `[gid]`。从引擎移除活动或等待任务，保留已写入的文件。当前会话保留最近 1000 条 RPC 移除记录，状态为 `removed`。 |
| `aria2.getGlobalStat` / `aria2.getVersion` | 无方法参数。分别返回任务数与速度、Swoop 版本与支持的特性。 |
| `system.multicall` | `[[{methodName, params}, …]]`。各子调用分别携带令牌，成功项为单元素数组，失败项为含 `code` 和 `message` 的对象。 |

`addUri` 支持以下选项。探测和实际传输都使用提供的请求头。保存时使用 Swoop 的同名文件策略。

| 选项 | 含义 |
| --- | --- |
| `header` | 单行请求头或请求头数组，如 `["Cookie: session=…", "User-Agent: MyClient"]`。FTP / FTPS 不接受 HTTP 请求头。 |
| `referer` | 来源页。若 `header` 中已指定 `Referer`，采用请求头中的值。 |
| `out` | 单个文件名，不能包含目录分隔符。省略或留空时沿用探测到的文件名。 |
| `dir` | 本机绝对目录。省略或留空时，按默认下载目录、最终文件名和分类规则选择目录；显式指定时直接保存到该目录。 |

GID 是 Swoop 文件任务 ID 的 16 位十六进制表示。桌面端添加的普通下载同样可以查询和控制。媒体转封装、站点抓取、BitTorrent、多个 URI 并行镜像和指定队列插入位置不在此接口范围内。

## 批量与错误

也可在一个 POST 里发送 JSON-RPC 请求数组，由各项 `id` 对应响应。没有 `id` 的通知没有响应项，整批均为通知时 HTTP 返回 204。请求体上限 1 MiB。批量和 `system.multicall` 每个请求最多执行 128 次方法调用，超限返回 `-32000`。

JSON 解析错误返回 `-32700`，请求结构无效返回 `-32600`，未知方法返回 `-32601`，参数无效返回 `-32602`。令牌无效、找不到 GID、探测失败或用户取消等调用错误返回 `1`，具体原因见 `error.message`。

方法参数与令牌格式可对照 [aria2 官方 RPC 手册](https://aria2.github.io/manual/en/html/aria2c.html#rpc-interface)。
