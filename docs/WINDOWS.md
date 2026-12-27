# Windows 执行端使用与排障

## 1. 启动

```powershell
# 蓝牙（默认）
.\target\x86_64-pc-windows-gnu\release\bsh-server.exe

# 先不用蓝牙，走本机 TCP 试跑
.\target\x86_64-pc-windows-gnu\release\bsh-server.exe --transport tcp --token EXAMPLE_ONLY_CHANGE_ME
```

启动横幅长这样：

```
bsh-server 0.1.0  (protocol 1)
  transport : bluetooth 02:00:00:00:00:01 channel 4 (service 00001101-0000-1000-8000-00805f9b34fb)
  mode      : exec
  shell     : cmd.exe
  cwd       : F:\AI\Bluetooth shell
  encoding  : auto
  policy    : no command filter (--deny / --deny-preset to add one)
  token     : 3f9c...（64 位十六进制）
              ^ type this exact string into the client
  service   : 00001101-0000-1000-8000-00805f9b34fb (Bluetooth short id 0x1101)

  Pair the phone with this PC first (Windows Settings > Bluetooth).
```

**三样东西要记下来交给客户端**：服务 UUID、RFCOMM 通道（如果用了 `--no-sdp`）、token。

按 `Ctrl+C` 停止。SDP 记录随进程结束自动消失（这是 Windows 的设计，不是 bug）。

**建议按 Ctrl+C 停，别强杀进程。** 服务端装了控制台事件处理函数：Ctrl+C 走优雅退出——
先关监听套接字（让阻塞中的 `accept()` 立刻返回），再注销 SDP 记录、关闭套接字。
强杀会跳过这些清理，蓝牙栈里可能留下半开的 ACL 链路，导致下一次连接失败
（安卓侧表现为 `read failed, socket might closed or timeout`）。

### 想在窗口里盯日志

```powershell
scripts\run-server-debug.cmd                     # 蓝牙 + 随机 token + debug 日志
scripts\run-server-debug.cmd --timeout-ms 2000   # 默认超时 2 秒
scripts\run-server-debug.cmd --no-auth           # 不校验 token（仅测试）
```

窗口不会自动关闭：服务端退出后会暂停，方便看最后的报错。
额外参数原样传给服务端，想同时落盘就加 `--log <文件>`。

---

## 2. 配对

1. Windows 设置 → 蓝牙和其他设备 → 添加设备 → 蓝牙 → 选手机。
2. 手机端确认配对码。
3. 之后手机端才能连上（默认要求已认证设备，见 `SO_BTH_AUTHENTICATE`）。

如果手机端不做 SDP 查询、而是直接按 MAC + 通道连接，那么**不配对也能连**，
前提是服务端用了 `--bt-open`（不要求认证）。

### 电脑找不到 / 手机搜不到电脑

* 确认蓝牙开关是开的，飞行模式没开。
* 确认 `Bluetooth Support Service`（服务名 `bthserv`）在运行：
  ```powershell
  Get-Service bthserv
  ```
* 蓝牙适配器的驱动要是微软自带的「Microsoft 蓝牙」协议栈（`BTH\MS_BTHBRB` 之类）。
  某些第三方适配器（尤其带自家管理程序的）会装自己的协议栈，AF_BTH socket 就用不了。

---

## 3. 自检（推荐每次都跑一下）

```powershell
.\target\x86_64-pc-windows-gnu\release\bsh-server.exe --bt-self-test
```

它做四件事：建 AF_BTH socket → bind 到某个 RFCOMM 通道 → `WSASetService` 发布 SDP 记录 →
**再用一次独立的 SDP 查询把记录查回来**，核对服务名和通道号。

看到这句就说明手机端按 UUID 一定能发现这个服务：

```
RESULT: the service is published and discoverable by UUID.
```

注意 Windows **不支持蓝牙自连接**（连自己会返回 `WSAEINVAL 10022`），
所以自检只能验证到「服务被发现」这一步，真正收发数据需要第二台设备。

---

## 4. 用参考客户端验证

`bsh-client` 既能走 TCP 也能走蓝牙，是排障利器。

```powershell
# 本机 TCP
.\bsh-client.exe --addr 127.0.0.1:8765 --token <token> -c "ver"

# 蓝牙（需要另一台开着 bsh-server 的电脑，或任意 SPP 服务端）
.\bsh-client.exe --bt-peer 02:00:00:00:00:01 --token <token> -c "ver"

# 只测连通性
.\bsh-client.exe --addr 127.0.0.1:8765 --token <token> --ping
```

交互模式（不带 `-c`）：一行一条命令，实时看输出，`exit` / `quit` 退出。

---

## 5. 两种执行模式怎么选

服务端默认 `--mode auto`：**客户端要哪种就给哪种**。安卓 App 上的「常驻 shell」
开关就是靠这个生效的。如果你把服务端固定成 `--mode exec` 或 `--mode shell`，
客户端的请求会被覆盖，服务端会在日志里打一条 WARN 提醒。

| | `--mode exec` | `--mode shell` |
| --- | --- | --- |
| 进程 | 每条命令一个新进程 | 一个常驻解释器 |
| 并发 | 支持（按 id 区分） | 串行 |
| 退出码 | ✅ 有 | ❌ 没有（常驻解释器不报） |
| 状态 | ❌ `cd` 不保留 | ✅ `cd` / `set` 都保留 |
| 超时/取消 | ✅ 杀整棵进程树 | ✅ 杀掉整个会话 |
| 交互性 | 可以喂 stdin | 完整终端透传 |

想看「命令有没有成功」就用 `exec`；想当远程终端用就选 `shell`。
平时不用加参数，客户端自己挑。

---

## 6. 超时

**默认没有任何超时**：`--timeout-ms` 和 `--max-timeout-ms` 都是 0，命令想跑多久跑多久。

| 参数 | 含义 |
| --- | --- |
| `--timeout-ms <n>` | 客户端**没表态**时用的默认超时；`0`（默认）= 不超时 |
| `--max-timeout-ms <n>` | **硬上限**，客户端要求的任何超时都会被压到这个值；`0`（默认）= 不设限 |

客户端可以显式要求某条命令永不超时（协议里是 `TIMEOUT_NONE`）：
安卓 App 上勾「不限超时」，命令行用 `bsh-client --no-timeout`（或 `--timeout-ms -1`）。

注意 `--max-timeout-ms` 是**硬上限**：一旦设了它，连客户端的「不限超时」也会被压到上限，
所以运维总能限制一条命令最长跑多久。想彻底关掉超时就让这两个参数都保持 0。

超时触发时会**杀掉整棵进程树**（Windows Job Object），不会留下野进程：

```
exec ... timeout=2000ms cmd="ping -n 5 127.0.0.1"
WARN  pid 17564 exceeded its 2000 ms timeout, killing process tree
exit id=1 pid=17564 code=1 flags=timed-out in 2006 ms
```

## 7. 编码问题

默认 `--encoding auto` 已经能正确处理简体中文 Windows（原理见 README 第 4 节）。

* 如果客户端只想拿到原始字节（比如要传二进制文件内容），用 `--encoding keep`。
* 如果服务端环境是日文/韩文，`auto` 默认按 OEM 代码页解码也能对付；
  也可以直接指定：`--encoding cp932`（日文）、`--encoding cp949`（韩文）、`--encoding big5`。

---

## 8. 常见报错

| 现象 | 原因 / 处理 |
| --- | --- |
| `socket(AF_BTH, ...) failed with Winsock error 10047` | 没有可用的蓝牙适配器，或装的是第三方协议栈。用 `--transport tcp` 先验证服务端本身 |
| `... error 10013` | 蓝牙被系统/策略禁用，检查适配器是否被禁用 |
| `bind(AF_BTH) failed ... 10048` | 该 RFCOMM 通道被占用，去掉 `--channel` 用自动分配，或换个通道 |
| `WSASetService(register) failed` | SDP 发布失败，通常是蓝牙栈状态异常，重启 `bthserv` 或重启电脑 |
| 客户端连不上、超时（10060） | 对方没开机 / 不在范围 / 没配对；或服务端没在跑 |
| 客户端报 10022 | 连的是**本机自己**的蓝牙地址——Windows 不支持 RFCOMM 回环 |
| 手机连上了但马上断 | 看服务端日志：多半是 token 不对（会记 `presented an invalid token`） |
| 命令卡住不返回 | 加 `--timeout-ms 10000`；或客户端发 `CANCEL` |

日志级别用 `--log-level debug` 能看到每条命令的 pid、超时和取消。

---

## 9. 日志

```powershell
.\bsh-server.exe --log-level debug --log .\bsh-server.log
```

日志行形如：

```
2026-09-19T08:05:00Z INFO  exec peer=127.0.0.1:54079 id=1 pid=10080 timeout=1200ms cwd=F:\... cmd="echo hi"
2026-09-19T08:05:00Z INFO  exit id=1 pid=10080 code=0 flags=ok in 121 ms
2026-09-19T08:05:00Z WARN  denied peer=127.0.0.1:54079 id=2 cmd="shutdown /s /t 0"
2026-09-19T08:05:01Z WARN  pid 7624 exceeded its 1200 ms timeout, killing process tree
2026-09-19T08:05:01Z INFO  session finished: 2 command(s), 1 denied, 486 byte(s) out
```

---

## 10. 安全建议

* **永远不要 `--no-auth`**，除非是在完全隔离的测试环境。
* token 用默认生成的随机值，别改成弱口令。
* 电脑上的蓝牙只在需要时打开；不用时关掉蓝牙比什么都强。
* 想更保守一点：`--deny-preset dangerous` 加上 `--timeout-ms 30000`，
  并且用 `--mode exec`（比常驻 shell 好控制）。
* 加 `--once`，用完一次就退出，适合「临时开一会儿」的场景。
