# 文件传输实现规格（从原版 MainActivity 精读而来）

> 来源：2026-10-02 派代理精读 `android/app/src/main/java/com/bshell/sender/MainActivity.kt`
> 的 2480–3620 行 + `ShellLink` / `BshNative` / `EventCodec` + Rust 侧 `transfer.rs` / `file.rs` / `jni.rs`。
> **这份是给 -m 版（Compose）重写用的规格**，不是文档。改动前先读它。

## 1. 三条彼此独立的路

### 1.1 选链路 `pickTransport()`
```
0 自动 → 有 WiFi 地址 ? WiFi : (蓝牙已连 ? 蓝牙 : null)
1 只蓝牙 → 蓝牙已连 ? 蓝牙 : null
2 只WiFi → 有 WiFi 地址 ? WiFi : null
null = 用户选的那条不可用 → 报 transport_need_bt / transport_need_wifi
```
**铁律：选不出链路就明说，绝不默默换另一条。**

⚠️ **两个地址不是一回事**：
- **文件传输**用 `wifiHostInput` + `wifiPortInput`，默认 **8899**
- **终端**用 `peerHostInput`（退 `wifiHostInput`）+ **8900**

### 1.2 蓝牙上传（泵模型）
1. 选文件：`ACTION_OPEN_DOCUMENT` + `EXTRA_ALLOW_MULTIPLE`
2. 本地文件先**拷进 cacheDir**（Rust 只会开普通路径，`content://` 不行）
3. 远端名 = 远端路径框非空则用它，否则本地文件名
4. `nativeFileBeginUpload(handle, localPath, name)` → 返回 size，<0 报 `nativeFileLastError()`
5. **泵循环 4ms**：`rc = nativeFilePump(h)` → **`flushPending()`** → `nativeFileProgress()`（`sent\ttotal\tfinished`）
   - **顺序不可反**：先推后写，否则队列涨到高水位、泵把自己卡住
6. `rc==0 && finished` 后还要**等 `outboxLen()==0`** 才算完（否则用户以为传完、最后几块还在内存）
7. 完成：`nativeFileReset()` + 收尾

⚠️ **蓝牙路不驱动批量队列**（老代码的 bug）：多选 + 蓝牙只传第一个。重写要么补上驱动，要么蓝牙下禁用多选。

### 1.3 WiFi 并行（1–64 线程）
- `nativeTransferStart(host, port, token, local, remote, threads, upload): Int`；**-1 = 上一个还在跑**（`transfer_busy`）
- **同一时间只允许一个传输**（Rust 侧全局 Mutex）
- 实际连接数 ≠ 用户选的值：`min(threads, max(1, total/128KiB))`。**实测 4 MB 拆 64 条比 1 条慢三倍**
- **上传两阶段 + Barrier**：阶段 1 每条连接 `FilePut` 等 `FileOk`（`offset==0` 那条会让服务端**截断**，必须发生在任何数据之前）；屏障放行后才发数据
- **续传只有上传有**（先探测对端已有字节数）；**下载没有续传**
- 取消 = 打标记，worker 在**块边界**收手；**不能在写文件中间中断**

### 1.4 蓝牙下载
1. **先 `beginTransfer(BT_DOWN)`、再 `requestFileGet`** —— 晚一步，带总大小的 `FileOk` 会被当无关回复丢掉，界面永远 `?`
2. 总大小来自先到的 `FileOk`（payload = `size\toffset\tpath`）
3. 数据块在读循环线程上**就地写盘**，只有刷界面才 post 回主线程
4. 结束时 `flush()` + `close()`

## 2. 进度 / 速率 / ETA（照抄，别自作聪明）

| 项 | 值 | 理由 |
|---|---|---|
| 轮询 | WiFi **300ms** · 蓝牙上传 **4ms** · 蓝牙下载**事件驱动** | |
| 进度条刻度 | **1000**（permille），显示时才 /10 | |
| 速率窗口 | **8 秒** | 3 秒时蓝牙 134~203 KB/s、ETA 在 50 秒~2 分 2 秒来回蹦（实测） |
| 平滑 | **EMA 0.8/0.2** | 窗口已摊平后再压掉台阶 |
| 显示限频 | **1 秒** | 采样密、显示疏；数字每 4ms 跳一次人眼看到的是「抖」 |

- `rateEtaSuffix(done, total)` 的第一个参数是**已完成字节数**不是速率（两个都是数字，极易传错）
- 速率 ≤0 时返回空串（**不显示「剩 --」**，会让人以为卡住）
- `humanDuration` 在原版里**硬编码中文** ✗ → 重写要收进资源

## 3. 目录浏览器

- 文本格式（蓝牙/WiFi **完全一致**）：第 1 行 = 实际路径；之后每行 `D|F \t 名字 \t 大小 \t 修改时间(秒)`
- 出错时整段以 **`!`** 开头
- `path` 传空串 = 对端**接收目录**本身
- 排序：目录优先，然后名字升序
- **蓝牙异步**（`requestFileList` → `onFileList`）· **WiFi 阻塞**（`nativeWifiList`，必须丢后台线程）
- 点文件 = **只把路径填进取回框**，不自动下载（用户可能还想看别的）
- **复制/移动的「选目录模式」**：`browserPickMode=(源, 是否移动)` → 打开浏览器 → 点目录 = 选定（**不进去**）→ 就地复制（同分区一次 `rename`，几十 GB 也快）
- 操作完**只刷新、不重开浏览器**（点完复制又弹一层窗很烦）

## 4. 属性对话框
**数据全部来自列表行**，不发额外请求 ✓ 名称 / 路径 / 类型 / 大小（仅文件 ✓ 含字节数）/ 修改时间（`mtime<=0` → `（未知）`）

## 5. 下载落点优先级
1. **手填目录**（建不了就 toast + **继续往下走**，不是失败）
2. **公共 `/sdcard/Download/BluetoothShell`**（要有权限）
3. **应用外部私有目录**
> **不用 cache**：系统随时清、用户根本找不到

## 6. Compose 重写的 28 条坑（照抄老写法会重新踩）

1. **远端名字自动 vs 手改**：路径框会存盘，上次传 `t64.bin` 就留下，用户接着选 APK 传过去还叫 `t64.bin`（文件对、名字是别人的）→ 必须有 `remotePathAuto` **且它也要存盘**
2. **滑块↔输入框回环** → 需要 `syncingThreads` 闸；输入半截值（`6` 想打 `16`）**不要 clamp**，失焦才规范化
3. **恢复设置期间禁止写回**（踩过）：否则拿别的字段默认值覆盖真实值
4. **速率窗口必须 8 秒 + 0.8/0.2**（实测依据见上）
5. **采样密、显示疏**；老实现把采样也一起节流了，解开要重新标定窗口
6. **`rateEtaSuffix` 收的是已完成字节数**
7. **蓝牙上传必须自己 `flushPending()`**（读循环正阻塞在 `input.read()` 上）
8. **「完成」不等于 socket 写完**（要等 outbox 排空）
9. **BT 下载先标记再请求**
10. **`FileOk` 是所有文件操作共用的回复**（问大小/下载/复制都发它）→ 别用 `copyPending` 布尔去猜归属，要请求 id
11. **Dialog `create()` 后必须 `show()`** → Compose 里「可见性」要独立 boolean
12. **复制完只刷新、不重开浏览器**
13. **取消不在写文件中间中断**；蓝牙取消也**不关连接**
14. **点文件只填路径、不自动下载**
15. **长按菜单用 `getString()` 字符串比较分派** ✗ 本地化一改就错 → 必须用 enum
16. **批量队列出错不能接着传**（地址错时会一个个白等）→ 有 error 就清空队列
17. **目标设备只信实际连上的那台**（实测显示成平板、实际连的是小米13）→ 宁可不显示也不显示错的
18. **链路不可用要报具体原因**
19. **程序写入输入框要抑制「用户改过」判定**（否则 adb 传一次参数就把自动填永久关掉）
20. **落点目录建不了要 toast + 回落**
21. **蓝牙路没有批量队列驱动**（老代码 bug）
22. **`browserPickMode` 只在 `confirmPick` 里被清空** → 点「关闭」退出后**残留**，下次正常打开点目录会变成 confirm ✗ → 必须随浏览器状态一起销毁
23. **`FileEnd` 的原因被丢弃**（`EventCodec` 硬编 `ok=true`，`ShellLink` 只调无参 `onFileEnd()`）→ 想显示原因要先改事件层
24. **`onFileData` 在蓝牙读循环线程上写文件** → Compose 里绝不能在那个线程碰 state
25. **`humanDuration` 硬编码中文**
26. **WiFi 下载无续传** → 不要给下载承诺「续传」
27. **单例约束**：BT 与 WiFi 也不能并行 → UI 必须能表达「有在途传输 → 禁用发起按钮」
28. **进度条刻度两套算法并存**（permille 与百分比）→ 统一成 permille

## 7. 已经做掉的部分（-m 版）

`ui/TransferPage.kt` 已实现：对端卡片、路径与线程、**目录浏览器**（列目录/进目录/上一级/刷新/条目菜单/属性/**就地复制与移动**）。
走的是 **WiFi 侧一次性调用**（`nativeWifiList` / `nativeWifiCopy`），**不依赖终端会话** ✓

**下一轮**：上传 / 下载（并行引擎 + 进度 + 速率 + ETA + 取消）+ 存储权限 + 下载落点。
