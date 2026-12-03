# UB共享rootfs双节点部署手册

[English](ub-shared-rootfs-deployment.md)

本手册部署源文件使用Direct I/O读取的共享lower路径。
示例命令应在核对目标机现状后执行，不得对活动或状态不明的UB部署进行全局清理。
先阅读[功能和依赖说明](ub-shared-rootfs.zh-CN.md)。

## 1. 两节点准备

1. 安装匹配的内核/OBMM、UB SDK及引擎，按SDK维护者的流程验证互联。
   准备普通SDK账号，本文示例为`aenv`，并授予供应商要求的访问权限。
   不以root运行SDK角色，也不关闭UID检查。
2. 按文档构建、安装Server、daemon、CLI、Provider及adapter。
   两端产物和adapter摘要应一致，Server/daemon沿用匹配的基线Firecracker。
3. 使用local模式制作模板，或导入已提交的模板。
   两端catalog中的不可变lower摘要和长度必须一致。
   源端`sourceRepository`需包含所有可能被请求的原始lower，文件名为
   `sha256_<hex>.overlaybd.commit`。
4. 使用部署CA签发两节点客户端证书及独立的源端服务端证书。
   服务端证书需匹配`tlsClient.serverName`，配置两份客户端叶证书的DER SHA-256。
   客户端和服务端密钥必须不同；不得提交私钥或关闭TLS校验。
   文件由root或SDK UID持有，不允许组或其他用户写；私钥不允许组或其他用户读取。

计算客户端证书指纹，不输出私钥：

```bash
openssl x509 -in node-a.crt -outform DER | sha256sum
```

在每台宿主机读取配置所需的运行时信息：

```bash
id -u aenv
id -g aenv
uname -r
cat /proc/sys/kernel/random/boot_id
cat /sys/module/obmm/srcversion
sha256sum /usr/local/lib/aenv/libaenv-ub.so
```

通过服务管理器取得真实UB引擎PID。示例中的`enginePid = 0`是无效占位值，必须替换。SDK UID/GID也使用0占位，
必须替换为普通SDK账号；配置校验会拒绝0。
每次启动均需确保模块srcversion及当前boot ID与配置一致。

## 2. 完成双节点配置

复制[node-a.json](../../../deploy/ub/examples/node-a.json)和
[node-b.json](../../../deploy/ub/examples/node-b.json)。它们是不能直接运行的配置模板。
替换所有`REPLACE_WITH_*`、示例UID/GID、引擎PID、状态路径、源目录及RFC 5737示例地址。

生成新的32位小写十六进制run ID，例如执行`openssl rand -hex 16`，两端使用同一个值。
两端run、预算、adapter、owner及证书指纹一致；`node`、`peerNode`、boot信息和节点路径分别配置。

| 配置项 | 含义 |
|---|---|
| `run` | 双节点共享缓存的新运行标识，不是模板ID |
| `ownerNode` | 持有共享目录及原始lower源目录的节点 |
| `tlsClient` | root和SDK角色访问源端协调器的认证配置 |
| `tlsServer` | 只在源端配置，固定两节点客户端证书指纹 |
| `sdk.uid/gid` | 真实普通SDK账号的UID/GID |
| `sdk.region` | 已安装SDK识别的region |
| `sdk.adapterSha256` | 已安装adapter摘要，每次重新构建后更新 |
| `sdk.stateDir` | 启动前不得存在；SDK自行创建，受保护的父目录属于SDK UID |
| `logicalBudgetBytes` | 容量预算，不是提前分配的内存；参考值64 GiB |
| `coverageLimitBytes` | SDK底层映射覆盖范围上限，须满足SDK校验 |
| `device.stateDir` | 已存在、root持有的新目录，用于root journal/WAL |
| `readerUid/Gid` | 连接broker的daemon客户端UID/GID |
| `sourceRepository` | 仅源端配置，保存原始不可变lower文件 |
| `sharedBlocks` | 必须为true；不支持旧容器或预建索引Provider模式 |

按需准备两份配置：root使用`/etc/aenv/ub/device.json`，SDK使用`/etc/aenv/ub/sdk.json`。
运行参数需一致；为使用各角色持有的私钥副本，TLS文件路径可以不同。
不要为了共用私钥路径而放宽私钥权限。

准备目录，先将`RUN`替换为选定的run：

```bash
install -d -o root -g aenv -m 0750 /etc/aenv/ub /run/aenv-ub
install -d -o root -g aenv -m 0750 /run/aenv-ub/root
install -d -o aenv -g aenv -m 0750 /run/aenv-ub/sdk
install -d -o root -g root -m 0755 /var/lib/aenv-ub
install -d -o aenv -g aenv -m 0750 /var/lib/aenv-ub/sdk
install -d -o root -g root -m 0700 /var/lib/aenv-ub/root
install -d -o root -g root -m 0700 /var/lib/aenv-ub/root/RUN
```

配置中的状态目录必须与实际目录一致。路径应为规范绝对路径，祖先目录不允许组或其他用户写入。
不要预建最终的SDK状态目录。示例将root和SDK的socket父目录分开，
因为每个listener要求直接父目录归自身UID持有。

两角色需能遍历对方socket父目录，并访问组权限允许的控制socket。
若daemon使用普通reader组，需要赋予其遍历root broker目录的权限，不授予写权限。
`/run`下目录在重启后需要按相同权限重新创建。

## 3. 启动服务

两端分别校验填写后的root配置：

```bash
agentenv-ub-provider validate /etc/aenv/ub/device.json
```

每个节点先以普通账号启动SDK角色，再以root启动特权角色。
使用服务管理器维护进程，日志保存在受限目录。
root启动会等待SDK初始化及两端就绪，因此两节点应并行推进启动。

```bash
# Ordinary SDK account, with its matching private key/config access:
agentenv-ub-provider sdk /etc/aenv/ub/sdk.json
# Separate privileged terminal/service:
agentenv-ub-provider root /etc/aenv/ub/device.json
```

代码块中的SDK命令在配置的普通SDK账号下执行，root命令在另一特权终端或服务中执行。
[SDK unit](../../../deploy/ub/agentenv-ub-sdk.service)和
[root unit](../../../deploy/ub/agentenv-ub-device.service)可作为起点，
需按SDK环境调整账号、权限和环境变量。

unit未配置`Restart=always`，避免盲目重启状态不确定的运行。
消费者仍引用共享内存时不得停止Provider。

两端Server配置：

```toml
[snapshot]
rootfs_backing_mode = "ub_shared"
shared_broker = "/run/aenv-ub/root/shared.sock"
```

broker路径应与Provider配置一致。其余Server配置、快照仓、daemon及Firecracker路径沿用正常部署。
两端统一使用宿主网络及API端口8000，并将CLI认证指向本节点Server。
`API_ADDR=0.0.0.0:8000`是显式示例，访问保护遵循原部署要求。

完成正常宿主机初始化后，前台启动Server的显式示例为：

```bash
API_ADDR=0.0.0.0:8000 server --config /etc/aenv/config.toml
```

使用配置的Server账号及仓库要求的capabilities运行。
broker的`readerUid/Gid`应匹配实际daemon账号，不应直接假设与SDK账号相同。
示例reader UID/GID为0，对应特权daemon；普通账号运行daemon时，替换这两个值并调整目录遍历权限。

按仓库已有机制启动daemon和Server，检查API健康、`aenv template ls`及`aenv ls`。
CLI若连接了其他节点，不能据此证明本节点Server正在运行。

## 4. 最小功能验证

1. 两端使用同一已提交模板，核对lower摘要和长度，确认各沙箱upper独立。
   启动两端沙箱，通过实际负载读取相同且此前未加载的lower数据。
2. 两端保存`agentenv-ub-provider status /etc/aenv/ub/device.json`结果。
   应为`faulted=false`；两端操作完成后目录pending为0。
3. 首次加载时源端`sourceDirectReads/sourceDirectBytes`应增加。
   重复访问应复用同一共享单元；消费端源文件读取计数为0可以是正常现象。
4. 对相同digest/block关联`UB_SHARED_FILLED`与`UB_SHARED_BOUND`，
   核对pool、slot、长度、hash和origin一致。仅metadata ready不能证明真实首次加载或同slot共享。
5. 在两端沙箱同一个可写路径写入不同内容，确认彼此不串写，并保存实际结果。
   不以沙箱ID不同代替隔离验证。
6. 删除测试沙箱，确认CLI/API为空且相应Firecracker和ublk消费者已退出。
   沙箱删除不等于UB pool已回收。

`status`给出实时计数和有界绑定样本；`inspect`重放journal/WAL。
初始JSON不是实时状态，不能作为最新pool或绑定目录。

## 5. 停止、回收与重启

两端沙箱及消费者均停止后，按顺序执行：

1. 源端执行`agentenv-ub-provider close /etc/aenv/ub/device.json`，关闭新请求准入。
2. 两端执行`agentenv-ub-provider drain /etc/aenv/ub/device.json`。
   若仍有租约、活动读取或待完成填充，处理后重试，不绕过检查。
   消费端drain会确认导入引用已释放。
3. 两端drain完成后，源端执行`agentenv-ub-provider finish /etc/aenv/ub/device.json`。
4. 核对SDK释放结果及journal中的全部OBMM窗口和对象，不只核对第一个卷。
   完成后再停止角色进程、归档日志。

不得用全局UB清理、卸模块或强杀活动引擎代替上述流程。
部分失败会保留状态供核查；宿主重启不证明远端导入、导出已释放。
不能删除状态或复用不确定的run来强行启动。

正常回收或重启后，重新核对引擎、内核、模块及boot信息，使用新的run和状态目录再部署。
完整异常恢复尚未验收。切回local前正常停止共享消费者，设置
`rootfs_backing_mode="local"`，删除`shared_broker`后重启Server。

## 6. 常见问题

| 问题 | 检查内容 |
|---|---|
| 权限或配置被拒绝 | 实际UID/GID、受保护的祖先目录、私钥和adapter权限 |
| 启动一直等待 | 两端root/SDK进程、mTLS、SAN、指纹及协调器网络 |
| 引擎或schema不匹配 | 支持的引擎摘要、长度和SDK版本，不关闭校验 |
| lower缺失或Direct I/O失败 | 源目录、digest文件名、不可变长度及文件系统对齐条件 |
| adapter映射或覆盖范围失败 | SDK头文件/运行库、region、adapter摘要和UB配额 |
| 沙箱恢复失败 | 首条Firecracker及daemon错误、Guest/Host依赖版本，不将所有失败归为Provider问题 |
| drain拒绝 | 活动租约、I/O、目录填充以及所有卷引用 |

55模板收益复现见[验证与复现说明](ub-shared-rootfs-validation.zh-CN.md)。
上述最小功能验证不能代替原实验的容量、耗时测量。
