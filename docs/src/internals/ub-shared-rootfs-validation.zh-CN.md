# 版本映射、整理审查与复现说明

[English](ub-shared-rootfs-validation.md)

## 代码来源与集成基底

功能来源为`feat/ub-demand-layered-source`，固定提交
`862fad865713c97f0c81e04cf50967a08aab847c`。
本次官方PR基于`boostkit/AgentENV:cow_1205`的
`8d3893bb6ed9cdde281d0cbc2673f4d5a90e4c85`，移入已整理分支`ubshare-rootfs`的
`663ef3b9c72e22e42b66ad0d85cc18e3e87429e3`。原整理基底为`master`的
`f0ab9d9e3a28cc28ee2e9d3fdfb16a499a215c7f`。集成基底不是UB功能代码来源。本次未引入memfile分支。

已通过的双节点Direct I/O版55模板实验使用以下混合构建组合：

| 组件 | 源码提交 | 参考产物SHA-256 |
|---|---|---|
| Server | a3aecb05accd4ac5d43ba8fc93fff24dd89fda83 | 6ec0351532f96d6170d3051da04868383d8b5aaa96a52699d96779335c61a165 |
| ublk-daemon | a3aecb05accd4ac5d43ba8fc93fff24dd89fda83 | 02305bef2a450045a70202ed8dcff86f118248956362c0f5eba4db41fe538650 |
| Provider | e1c2798a1ce09b9aabde4e1883a08c97ef8fc0e1 | 2117cb5e20168508fbefd07effb03f8101b650c79d1900709996db2a0e0df158 |
| SDK adapter | 8e746d4b43f4e965b5364a1db79013164a5cb29e | d71053232de42bc10a3412383a2983daa66e5125b73bcb365f262c6a40f6cce6 |

参考CLI摘要为`4ca811b81cf3020666a516b144f4ae272dcac197d08666960673c225fc15c082`。
这些摘要标识历史实测产物。重新构建本PR得到的是新产物，不自动与其逐字节相同，
也不因摘要表存在而视为已经验证。

## 整理范围与行为映射

| 原功能 | PR位置 | 处理方式与行为 |
|---|---|---|
| 共享lower读取、租约及socket协议 | overlaybd backend/shared_lower.rs | 保留读取、准入、取消及租约函数；移除可选实验trace包装 |
| 源文件Direct I/O及安全目录遍历 | ub-demand runtime.rs | 保留read_source_block/open_repository，对齐、尾部长度、no-follow和无缓冲fallback不变 |
| 绑定、地址及窗口分配 | ub-demand runtime.rs | 保留read_shared/shared_address/shared_window/attach_pool/slot |
| 目录分配、去重和发布 | ub-demand directory.rs | 保留acquire_shared/shared_index/reserve及日志增量函数；删除不可达旧Acquire分支 |
| journal、SDK、origin核验及C++ adapter | ub-demand | 除Rust格式化外保持实现，保留引擎身份检查 |
| slot UAPI及设备打开 | ub-demand obmm.rs | 保留实际ioctl和设备检查；删除旧ext4挂载、FIEMAP及轮询miss辅助逻辑 |
| 源端填充 | ub-demand runtime.rs | 保留共享分支，删除旧层栈/容器fallback；配置要求sharedBlocks=true |
| root启动和回收 | ub-demand runtime.rs | 保留租约、活动I/O、pending检查、全部窗口回收及消费端先释放顺序；删除旧挂载和miss线程状态 |
| 配置和运行时视图 | src/cfg.rs、runtime_support.rs、overlaybd config.rs | 仅暴露local/ub_shared，默认local；拒绝旧索引/容器配置；保留不可变、内容寻址视图 |
| 快照和daemon生命周期 | sandbox.rs、posixfs/runtime.rs、daemon/server.rs | 保留UB设备删除和引用检查；local设备复用路径保持 |
| local backend及IoCtx | master已有文件 | 恢复为未改动版本，排除实验读取trace |
| 构建和安装 | workspace、Makefile、release/install/container、deploy/ub | 纳入Provider，提供adapter构建测试命令和配置示例 |
| 报告、中转和现场材料 | 不移入PR | 不包含原始日志、任务中转、私有负载及实验报告 |

[函数比对清单](ub-shared-rootfs-core-audit.json)选取46项函数或文件，
统一rustfmt后归一化注释、空白和尾逗号，其中45项一致；
serve_sdk仅移除了旧可选manifest检查。
这属于代码审查证据，不是端到端等价性证明。
旧分支删除、默认模式收敛及旧标注拒绝检查另行审查。
对于有效共享配置，未有意修改数据路径算法、限制、锁范围或释放顺序。

PR保留测试专用SDK fixture，检查adapter动态表容量和句柄复用。
它不链接到生产adapter，也不部署到节点，是回归测试，不是运行时打桩。

## 本PR验证状态

- 已完成：变更和新增Rust文件的格式、语法解析检查。
- 已完成：上述核心函数及local backend比对。
- 已通过：离线、锁定Cargo workspace metadata核验，21个成员。
- 已完成：发布前文档、配置、链接及敏感信息模式检查。
  示例使用明确占位符和RFC 5737文档地址。
- ARM64 cargo check/tests已尝试，但尚未进入应用代码检查：
  Windows拒绝执行Cargo生成的serde_core构建辅助程序，报`Access denied`。
  这不是编译通过，也不能排除编译错误。
- C++ adapter语法和测试已尝试，编译器报`AccessDenied`。
- 原生Linux/ARM64编译、测试及真实硬件验证仍待完成。
- 未修改M/N服务，未重新执行55模板实验。

原生检查完成前PR保持草稿。不能把原实验通过结果当作本PR整理后版本已通过。

在支持的Linux构建主机上执行：

```bash
cargo fmt --all --check
cargo check --locked -p agentenv-ub-provider --tests
cargo test --locked -p agentenv-ub-provider
cargo test --locked -p overlaybd --lib
cargo test --locked -p uvm-ublk-daemon --lib
cargo check --locked -p agentenv --bin server -p uvm-ublk-daemon
make test-ub-adapter
```

随后使用真实SDK构建，按[部署手册](ub-shared-rootfs-deployment.zh-CN.md)完成双节点最小验证，
核对源文件计数、同slot证据、独立upper及正常回收。
SDK mock测试不能替代硬件验证。

## 55模板复现条件

向负载维护者取得原始已提交模板及轨迹。受限镜像、轨迹不随PR公开。
输入SHA-256为`c21ba6a9a05db5cd3d6459e55c2b18fbd7f577f4320910e4e8392a09f4582e03`。

| 项目 | 参考条件 |
|---|---|
| 规模 | 两端各相同55模板，各55沙箱并发，共110沙箱 |
| 单沙箱资源 | 2 vCPU、4096 MiB |
| 宿主机 | 双路Kunpeng 950 7592C，192物理核/384线程，4 NUMA，MemTotal约1505.29 GiB，NVMe/ext4 |
| lower集合 | 307唯一原始文件，637次模板引用，实际总长66,793,914,368字节 |
| 负载 | 4598输入记录含55结束标记，每端执行4543动作 |
| 时序 | 保留原动作顺序、延时和login-shell合同；命令期限Guest 300s、CLI 330s |
| UB | 新双节点run，64 GiB预算、128 MiB pool、256 KiB单元、4 GiB窗口；ublk容量2048 |
| 冷态 | 准备完成后只驱逐选定lower缓存，并以mincore核验驻留为0；UB pool和绑定为0。重启进程不等于冷态 |
| 执行 | 两端启动55并发批次；外部完成通知前先保留本机端点；失败和取消结果保留；采完端点再删除沙箱 |
| 功能判定 | 每个沙箱及动作都有结果，区分业务非零退出与平台超时、传输失败 |
| 容量口径 | 在相同标注阶段比较两端lower驻留与全局唯一UB分配；READY是有效载荷，不是分配容量 |
| 其他内存 | upper、内存快照、GuestRAM、服务及Host统计分别报告，不叠加重叠的RSS/PSS/Cached |
| 统计限制 | 每模式单轮，轨迹含主动延时，不声称统计显著或纯I/O提速 |

参考轮次两端各完成55轨迹、4543动作，每端555个业务非零退出，无平台超时和传输失败。
lower文件驻留两端均为0，唯一UB分配12.25 GiB；local两端lower驻留为22.17 GiB。
这是历史lower专项结果，不是本PR的新测试结果。
原Direct I/O轮次在测量端点保留了pool，新部署仍需独立验证正常回收。

两模式应保持模板、输入和资源一致。原始端点时间戳、源文件Direct I/O计数、
pool/slot/hash/origin及清理证据与产物摘要保存在私有证据中。
原始负载和完整SDK构建来源仍是外部复现前提。
不得替换为合成负载后声称复现了原收益。

## 官方集成与下一轮55模板测试

官方基底新增了upper数据Direct I/O及vPause pageout worker调整，本分支均保留，
没有回退到历史实验状态。因此这是新的待测版本：沿用原输入和条件，重新构建所需产物，
记录新摘要，先完成原生构建、测试及最小共享/回收验证，再执行55并发轨迹。

新local/UB性能对照应使用同一集成基底，避免将改变upper I/O后的UB版与旧local结果
当作严格配对实验。历史22.17/12.25 GiB数据仅作参考，不代表本次官方PR版本已经复现。
