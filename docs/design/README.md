# 设计文档

状态：全部为草案，未实现。

- 总览
  - [layering.md](layering.md) — 三层划分与层间接口
- 接口层
  - [interface-layer.md](interface-layer.md) — 文件系统与进程、CLI 需要的能力、待设计事项
- 命名层
  - [naming-layer.md](naming-layer.md) — inode、目录项、改名与删除时机、权限、打开的文件
- 数据层
  - [data-layer.md](data-layer.md) — 数据模型、读写路径、整理、元数据表
  - [placement.md](placement.md) — 放置策略：副本要求、缓存、读写策略
  - [reclaim.md](reclaim.md) — 回收：待删除表、租约、gc 命令
  - [concurrency.md](concurrency.md) — 并发：blob 锁与缓冲、读的一致性
- 存储层
  - [storage-layer.md](storage-layer.md) — 驱动接口、错误分类、持久性约定、存储管理器、本地目录驱动
- 检查工具
  - （未设计）核对孤儿 blob、孤儿 object、指向不存在 blob 的记录、校验和、副本一致性
- 控制面（与上面各层并列，不在数据路径上）
  - [locations.md](locations.md) — 位置管理：存储位置的状态，以及添加、只读、下线、上线、排空、移除
  - 驱动管理：目前只在 [layering.md](layering.md) 的“驱动管理”一节中描述
- 测试与验证
  - [testing.md](testing.md) — 参照模型、随机测试、崩溃与故障注入、构建顺序、端到端场景
- 测量
  - [benchmarks.md](benchmarks.md) — 第一版的粗略测量和发现的问题
