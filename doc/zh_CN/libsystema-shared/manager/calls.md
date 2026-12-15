# calls

所属模块：`libsystema_shared::manager::calls`

## 简介

常用 `manager.*` 请求的类型化封装。每个函数都通过
[`ControlClient::call`](./ControlClient.md#方法) 发送请求；应答 `success == false`
时把服务端 `message` 转成 `anyhow::Error`。

## 函数

| 签名 | 请求方法 | 返回 |
| --- | --- | --- |
| `list_views(client) -> Result<Vec<UnitView>>` | `manager.list_views` | 当前全部单元视图，用于初始化镜像 |
| `unit_view(client, name) -> Result<UnitView>` | `manager.unit_view` | 单个单元视图；服务端会把别名解析为规范名 |
| `list_jobs(client) -> Result<Vec<JobInfo>>` | `manager.list_jobs` | 当前在途 job |
| `load_unit_view(client, name) -> Result<(LoadUnitResult, UnitView)>` | `manager.load_unit` + `manager.unit_view` | 确认单元已注册并取视图 |
| `get_unit_by_invocation(client, invocation_id) -> Result<String>` | `manager.get_unit_by_invocation` | 规范单元名 |
| `get_unit_by_pid(client, pid) -> Result<String>` | `manager.get_unit_by_pid` | 规范单元名 |

## 使用示例

初始化镜像：

```rust
use sysa::manager::calls;

let units = calls::list_views(&client).await?;
let jobs = calls::list_jobs(&client).await?;
mirror.seed(units, jobs);
```

按名字解析并确保单元已加载：

```rust
let (load, view) = calls::load_unit_view(&client, "nginx.service").await?;
let active_state = view.status.as_ref().map(|s| s.active_state.as_str()).unwrap_or("");
println!("{} -> {}", load.name, active_state);
```

## 说明

- start / stop / restart / reload / try-restart / reload-or-restart 已作为
  [`ControlClient`](./ControlClient.md#方法) 的方法封装（内部统一走
  `manager.enqueue`，用 `job_type` 区分动作）；只有需要自定义作业模式时才直接
  调用 `client.enqueue(..)`。完整示例见
  [`ControlClient`](./ControlClient.md#使用示例)。
- 这些函数都是“一问一答”；推送事件请用
  [`ControlClient::events`](./ControlClient.md#方法) 配合
  [`ControlEvent`](./ControlEvent.md)。

## 相关 API

- [`ControlClient`](./ControlClient.md)：底层 `call` / `events`。
- [`UnitView`](../../../README.md)：控制面单元视图模型（生成的 protobuf 类型）。
