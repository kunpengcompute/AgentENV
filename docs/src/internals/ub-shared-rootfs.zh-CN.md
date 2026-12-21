# UB共享rootfs lower

[English](ub-shared-rootfs.md)

本功能在两台Linux ARM64宿主机之间共享不可变的OverlayBD rootfs lower块。
每个沙箱保留独立的可写upper；内存快照、GuestRAM和附加卷沿用原有路径。

支持的共享模式为 **UB共享模式（源文件使用Direct I/O读取）**。
默认使用`local`，需要显式选择`ub_shared`。不提供源文件缓冲读取fallback，
也不需要提前生成模板到UB slot的索引。

## 架构与读取流程

```text
沙箱 → ublk/OverlayBD → SharedLowerFile → 本节点Provider root独立服务
                                             ↓ 对齐的Direct I/O
                                      OBMM只读设备 → 共享UB slot
                                             ↑
全局首次缺数据：源端使用Direct I/O读取原始lower文件，
                填充并校验slot，随后发布READY。
```

Provider独立于Server和daemon运行：每台宿主机分别运行一个特权root角色和
一个普通用户SDK角色，供多个沙箱共用。源端SDK角色承载经过认证的共享目录，
按`(lower digest, 256 KiB块号)`去重并分配pool/slot。

消费端导入同一份底层共享内存，核对origin和摘要，再通过OBMM绑定slot。
已经完成本地绑定的读取只经过本节点Provider和设备，返回数据仍通过本地Unix socket传给daemon。
这不是Guest直接映射UB，也不是零拷贝路径。

OBMM注册SDK提供的共享内存并绑定设备偏移。pmem/DAX提供内核设备访问支持；
本实现用`O_DIRECT`读取设备，不使用用户态DAX mmap。SDK pool为128 MiB，
设备窗口为4 GiB，在配置预算内按需增加。两个节点映射同一slot不代表分配两份数据。

local模式在各宿主的lower文件页缓存中保留数据；共享设备Direct I/O绕过设备页缓存，
源文件Direct I/O同时避免源端留下另一份lower文件缓存。upper缓存、临时缓冲区、
GuestRAM和服务开销不会因此消失。计量时必须包含源文件驻留，共享pool只计一次。

## 支持环境与依赖

- 两台具备UB互联的ARM64 Linux宿主机，以及配套的公共NC共享内存SDK头文件和库。
  没有相应硬件时，本功能不会模拟共享路径。
- OBMM stable demand UAPI v1、`/dev/obmm_pmem`及只读`/dev/ubpmem_roN`设备。
  内核基线为[feat/obmm-stable-demand-baseline](https://gitcode.com/Igali/kernel/tree/feat/obmm-stable-demand-baseline)。
- 参考实验使用openEuler 24.03 LTS-SP3，内核为
  `6.6.0-145.3.34.165.oe2403sp3.aarch64`。配置核验运行内核、当前boot ID、
  OBMM模块srcversion、引擎PID和adapter SHA-256。
- `provenance.rs`只接纳已审阅的UB引擎：SHA-256为
  `22ce7d2f4309765d18e4df41a8a2941aacd023cac46d8f135aee0cd4a2e19d45`，
  长度9,704,056字节。这是元数据解析的版本兼容及安全检查，不是测试打桩。
  更换SDK或引擎需要独立审阅，不能通过关闭检查适配未知ABI。
- 源文件所在文件系统必须支持对齐的Direct I/O。不兼容的文件系统、长度变化、
  符号链接和短读取会明确失败，不会静默改用缓冲读取。

完整SDK发行来源及参考内核的精确构建提交尚未完全核收。
部署前需向环境维护者取得匹配的SDK与内核，不声称所有依赖都能从公开源码完整重建。

## 构建与安装

在支持的Linux ARM64环境安装仓库要求的Rust及原生依赖，然后执行：

```bash
cargo build --release --locked -p agentenv --bin server -p aenv --bin aenv \
  -p uvm-ublk-daemon --bin uvm-ublk-daemon \
  -p agentenv-ub-provider --bin agentenv-ub-provider
make build-ub-adapter \
  UB_SDK_CXXFLAGS="-I${UB_SDK_INCLUDE}" \
  UB_SDK_LDFLAGS="-L${UB_SDK_LIB} -Wl,-rpath,${UB_SDK_LIB} -lubs_mem"
sha256sum target/release/server target/release/uvm-ublk-daemon \
  target/release/agentenv-ub-provider target/libaenv-ub.so
```

adapter需要公共SDK头文件`ubs_mem.h`及其匹配运行库。库名和目录可能随SDK发行包变化，
链接参数以供应商说明为准。将可执行文件安装到`/usr/local/bin`，adapter安装到
`/usr/local/lib/aenv/libaenv-ub.so`，由root持有且不允许组或其他用户写入。
每次部署记录工具链、源码提交和所有产物摘要。

### Firecracker

本功能复用基线已有的Firecracker依赖，没有新增Firecracker补丁：

- [官方v1.15.1源码](https://github.com/firecracker-microvm/firecracker/tree/f82c0bd0f0a74015642a0d452880f3ad10147b14)。
- [实际补丁源码](https://github.com/YXalix/firecracker-aenv/tree/b469e84565ffb4e87c74e21a1204839b6cda4657)，
  标签`v1.15.1-patch-v3`。
- [发布包和变更说明](https://github.com/YXalix/firecracker-aenv/releases/tag/v1.15.1-patch-v3)。
- [依赖声明](../../../config/deps_manifest.toml)固定下载模板；选择对应ARM64发布包。

AgentENV已有调用依赖脏内存范围元数据和预配置TAP FD。
仅关闭`preopen_tap`不足以保证所有快照操作兼容官方原版。
应保持快照格式兼容；官方原版直接替换尚未验证。上述URL不等同于本项目的完整离线归档。

## 配置与部署

完整双节点配置、权限、启动及回收顺序见[部署手册](ub-shared-rootfs-deployment.zh-CN.md)。
节点路径和凭据不应进入已提交的快照。模板保持原有可移植格式，只有运行时视图选择共享broker。

## 支持边界

- 当前为两节点、单一共享目录owner，不支持任意集群成员或自动故障转移。
  `run`标识共享缓存的一次运行，不是模板ID。
- 多模板、多沙箱共享不可变块；尚无在线淘汰。
- 正常回收后使用新的run和状态目录。不保证异常退出后的自动接管和不确定引用恢复。
- 读取准入、消费者租约和控制连接上限保持已验证实现。
  55模板通过不代表任意并发规模已验证。
- memfile/Memfd GuestRAM共享是独立功能，不包含在本方案内。

版本对应关系、整理审查和验证要求见[验证与复现说明](ub-shared-rootfs-validation.zh-CN.md)。
