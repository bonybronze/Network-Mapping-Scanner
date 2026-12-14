# 扫描缓存管理

扫描器会在 SQLite 状态库中保存尚未上传的任务 ID、upload ID、批次进度和扫描观察结果。
确认这些数据不再需要时，可以在扫描器停止后执行：

```sh
cyberspace-mapping-scanner --config config.toml cache clear
```

命令默认只清除当前配置所对应服务端 origin 的 `pending_upload` 及其关联 `observation`。
扫描器 ID、运行令牌和运行时配置均保留。清理前会显示待清任务与观察结果数量，并要求确认。
非交互环境必须显式使用 `--yes`：

```sh
cyberspace-mapping-scanner --config config.toml cache clear --yes
```

其他选项：

```sh
# 只检查，不修改状态库或旧 JSON 文件
cyberspace-mapping-scanner cache clear --dry-run

# 清除状态库中所有服务端 origin 的待上传结果
cyberspace-mapping-scanner cache clear --all-origins --yes

# 同时清除服务端下发的运行时配置缓存，身份仍然保留
cyberspace-mapping-scanner cache clear --include-runtime-config --yes
```

如果 `--state-file` 指定的旧版 JSON 状态文件仍存在，成功清理 SQLite 后也会删除该活动
文件；已经迁移并以 `.migrated` 结尾的归档不是活动缓存，不会删除。

状态库使用与扫描进程同生命周期的独占锁。因此扫描器正在运行、另一个维护命令正在执行，
或两个扫描器错误地共用同一状态库时，命令会拒绝打开状态库。不要删除 `.lock` 文件来绕过
该保护；应先停止持有状态库的扫描进程。

清除缓存会永久丢弃尚未上传的扫描结果，且不会通知服务端取消任务。需要正常完成或取消任务
时，应优先让扫描器恢复连接并完成协议流程。

## 被拒绝的上传

结果上传收到 400、413 或 422 时，扫描器将任务上报为不可重试失败，再将待上传结果、
任务身份和批次进度保存到状态库的 `upload_archive`，原因记为 `invalid_result_payload`。
暂时性的失败上报会在租约有效期内重试；租约已丢失时仍保留隔离副本。归档成功后继续心跳
和领取任务，重启也不会自动重发该批次。401、403、维护和暂时性网络错误沿用原有处理。

归档复用已有保留限制：最多 10 份、合计 64 MiB、7 天，清理在新增归档时执行。
单份超过 64 MiB 或写入失败会保留活动缓存并停止进程，不会静默丢弃结果。
需要保留证据时，请在超过保留限制前备份状态库；`cache clear` 不会清除这些隔离副本。
控制台错误诊断显示 `ResultBatchUploadQuarantined`，可关联任务和失败批次排查。

## 诊断队列

`cache clear` 不清除独立的 `*.diagnostics.sqlite3` 和 `*.diagnostics-spool/`。扫描错误事件、日志快照和采集任务按[远程诊断](DIAGNOSTICS.md)的确认与留存规则处理。
