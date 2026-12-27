# 构建环境说明（离线 / 无 MSVC）

这台机器有两个不太常见的限制，工程是围绕它们设计的，换机器时请照着来。

## 1. 现状

| 项目 | 情况 |
| --- | --- |
| Rust | `1.98.1`，工具链 `stable-x86_64-pc-windows-msvc`，在 `$env:USERPROFILE\.cargo\bin`（不在 PATH 里） |
| MSVC 链接器 | ❌ 没装 Visual Studio / Build Tools，全盘找不到 `link.exe` 和 `kernel32.lib` |
| crates.io | ❌ 这个进程里 HTTPS 全线失败（`schannel: SEC_E_NO_CREDENTIALS`），HTTP 正常；Node 的 TLS 正常 |
| 解决方案 | **零第三方依赖** + 下载便携 MinGW（w64devkit）+ 用 `x86_64-pc-windows-gnu` 目标链接 |

## 2. 依赖情况

整个工作区 **没有任何外部 crate**：

* `bshell-proto`：手写分帧 + 二进制消息编解码。
* `bshell-core`：`std::process` 起子进程，`std::thread` + `mpsc` 做并发，
  Win32（Job Object、代码页转换、Winsock 蓝牙）全部用 `extern "system"` 手写 FFI。
* CLI 参数解析、日志、时间戳格式化（含公历换算）都是手写的。

所以只要有个链接器就能构建，不需要网络。

## 3. 工具链

`.tools/w64devkit/` 是从 [w64devkit](https://github.com/skeeto/w64devkit) v2.10.0 解出来的
便携 GCC（GCC 16.2.0），只用来当链接器。

`x86_64-pc-windows-gnu` 的 rust-std 只带了 `crt2.o` / `dllcrt2.o`，缺 `libgcc_eh.a`
（GCC 16 已经把它并进 `libgcc.a` 了）。Rust 的链接命令行里写死了 `-lgcc_eh`，
所以 `.tools/extra-libs/libgcc_eh.a` 是一个**空的归档**，纯粹占位：

```powershell
& .\.tools\w64devkit\bin\ar.exe crs .\.tools\extra-libs\libgcc_eh.a
```

纯 Rust 程序不需要 `libgcc_eh` 里的东西（异常展开走 Rust 自带的 `libunwind`）。

## 4. `.cargo/config.toml`

工作区根目录下的配置决定了这一切：

```toml
[build]
target = "x86_64-pc-windows-gnu"

[target.x86_64-pc-windows-gnu]
linker = "F:\\AI\\Bluetooth shell\\.tools\\w64devkit\\bin\\gcc.exe"
rustflags = ["-L", "F:\\AI\\Bluetooth shell\\.tools\\extra-libs"]
```

**注意**：cargo 的配置是按**当前工作目录**向上查找的，不是按 `--manifest-path`。
所以任何 cargo 命令都要在 `F:\AI\Bluetooth shell` 目录下执行，否则会退回 MSVC 目标并报
`linker link.exe not found`。

```powershell
$env:Path = "$env:USERPROFILE\.cargo\bin;$env:Path"
cd "F:\AI\Bluetooth shell"
cargo build --release
```

## 5. 换一台机器怎么重建

### 情况 A：新机器有正常的 MSVC / VS Build Tools

删掉（或改掉）`.cargo/config.toml` 里的 `[build] target` 和 `[target....] linker`，
直接 `cargo build --release` 即可。代码是纯 `std`，两个目标都能编。

### 情况 B：新机器也没有链接器

```powershell
# 1) 下载 w64devkit（约 64 MB）
#    https://github.com/skeeto/w64devkit/releases/download/v2.10.0/w64devkit-x64-2.10.0.7z.exe
#    如果 schannel 坏了就用 Node 下（仓库里的 .tools/fetch.mjs 就是干这个的）：
node .tools\fetch.mjs `
  "https://github.com/skeeto/w64devkit/releases/download/v2.10.0/w64devkit-x64-2.10.0.7z.exe" `
  ".tools\w64devkit.7z.exe"

# 2) 自解压
& .\.tools\w64devkit.7z.exe -y "-oF:\AI\Bluetooth shell\.tools"

# 3) 造 libgcc_eh.a 占位
New-Item -ItemType Directory -Force .tools\extra-libs | Out-Null
Push-Location .tools\extra-libs
& ..\w64devkit\bin\ar.exe crs libgcc_eh.a
Pop-Location

# 4) 改 .cargo/config.toml 里的两个绝对路径
# 5) 构建
cargo build --release
```

### 关于 HTTPS

这台机器上 PowerShell / curl 的 HTTPS 是坏的（schannel 拿不到凭证），但 **Node 的 HTTPS 正常**。
需要下载东西时用 `.tools/fetch.mjs`：

```powershell
node .tools\fetch.mjs <url> <输出文件>
```

cargo 自己用的是 schannel，所以**不能**直接 `cargo add` / `cargo fetch`。
这也是本工程坚持零依赖的原因之一。

## 6. FFI 结构体布局怎么保证正确

手写 Win32 FFI 最容易错的就是结构体对齐。工程里用了一个 C 探针来消除这个风险：

```
.tools/ffi-oracle/oracle.c     # 用 MinGW 头文件打印 sizeof / offsetof
.tools/ffi-oracle/oracle.exe
```

```powershell
& .\.tools\w64devkit\bin\gcc.exe -O0 -std=c11 -D_WIN32_WINNT=0x0601 `
    -o .tools\ffi-oracle\oracle.exe .tools\ffi-oracle\oracle.c -lws2_32
& .tools\ffi-oracle\oracle.exe
```

它输出 Rust 侧每一项对应的真值，例如：

```
sizeof(SOCKADDR_BTH) = 30          <-- 注意：packed！
  offsetof(SOCKADDR_BTH, btAddr) = 2
sizeof(WSAQUERYSETW) = 120
sizeof(JOBOBJECT_EXTENDED_LIMIT_INFORMATION) = 144
ws2_32!WSASetServiceW = ok
```

`ws2bth.h` 里有 `#include <pshpack1.h>`，所以 `SOCKADDR_BTH` 是 **1 字节对齐、总共 30 字节**。
如果按自然对齐写成 `#[repr(C)]` 会变成 40 字节，`bind()` 会一直返回 `WSAEFAULT`。
Rust 侧对应 `#[repr(C, packed)]` + `const _: () = assert!(size_of::<SockaddrBth>() == 30);`
这样的编译期断言，布局错了直接编不过。

## 7. 跑测试

```powershell
cd "F:\AI\Bluetooth shell"
cargo test --workspace
```

117 项；其中会真的起 `cmd.exe` 子进程、真的开 TCP 回环、真的操作蓝牙适配器（绑定 + SDP 查询）。
测试里所有会产生副作用的命令都限定了范围（临时目录、固定端口、超时兜底）。

## 8. 本机环境备忘录

* 蓝牙适配器地址：`02:00:00:00:00:01`（Microsoft 蓝牙协议栈，`BTH\MS_BTHBRB` 等已注册）
* `Get-PnpDevice -Class Bluetooth` / `Get-CimInstance Win32_PnPEntity` 在本会话里**查不到**蓝牙设备
  （被静默拦掉了），但 AF_BTH socket 是可用的——所以判断有没有蓝牙要以实际 socket 调用为准。
* Node `v24.21.0` 可用；PowerShell 执行策略禁止跑 `npm.ps1`，需要时用 `npm.cmd`。
