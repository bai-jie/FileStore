# 设计文档

状态：全部为草案，未实现。

- 总览
  - [layering.md](layering.md) — 三层划分与层间接口
- 命名层
  - （未设计）
- 数据层
  - [data-layer.md](data-layer.md) — 数据模型、读写路径、整理、元数据表
  - [placement.md](placement.md) — 放置策略：副本要求、缓存、读写策略
  - [reclaim.md](reclaim.md) — 回收：待删除表、租约、gc 命令
  - [concurrency.md](concurrency.md) — 并发：blob 锁与缓冲、读的一致性
- 位置管理（控制面）
  - [locations.md](locations.md) — 存储位置生命周期：状态、添加、只读、下线、上线、排空、移除
- 存储层
  - [storage-layer.md](storage-layer.md) — 驱动接口、错误分类、持久性约定、存储管理器、本地目录驱动
- 接口层
  - （未设计）
