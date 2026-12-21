# UserApp 库表结构对比与对齐

把一个 UserApp 的 PostgreSQL 库表结构（表、列、主键/唯一/检查/外键/排他约束、索引、序列、枚举、域、扩展、schema）对齐到一份目标快照。输入是**两份完整快照 SQL**（通常是 `pg_dump --schema-only` 的导出），不直接比较两个活库；典型用法是 dev 环境导出当作目标、prod 环境导出当作当前，生成差异 DDL 后在 prod 执行。

三个接口都在 `/api/v1/userapp/db/` 下，鉴权与错误信封同其它 UserApp 接口；请求/响应字段以运行时 OpenAPI（`/api/docs`）为准。

| 接口 | 作用 |
|---|---|
| `POST /api/v1/userapp/db/{app_stage}/schema/export` | 容器内执行 `pg_dump --schema-only --no-owner --no-privileges`，返回快照 SQL、库名、服务端版本、语句数。`app_stage` 为 `dev`/`prod`，prod 未运行时自动唤醒并等 PG 就绪 |
| `POST /api/v1/userapp/db/schema/diff` | 纯计算，不触碰数据库：两份快照 → 结构化变更 + DDL + `plan_hash` |
| `POST /api/v1/userapp/db/{app_stage}/schema/apply` | 用相同输入重算计划并校验 `expected_plan_hash`，在目标环境容器内执行，执行后重新导出核对 |

## 快照源

每个快照源二选一：`{"sql": "<内容>"}` 直接给 SQL；`{"export": {"app_stage": "dev", "database": "可选"}}` 让服务端从对应环境导出（请求需带 `app_id`，两个源的环境必须一致）。单份快照超过 `RCODER_USERAPP_SCHEMA_MAX_BYTES`（默认 16 MiB）直接报错，不截断。

## 快照解析规则

- 必须是**完整快照**：接受 `CREATE` 以及 pg_dump 会出现的 `ALTER TABLE ... ADD CONSTRAINT / ALTER COLUMN ... / ATTACH PARTITION`、`ALTER SEQUENCE ... OWNED BY`、`ALTER TYPE ... ADD VALUE`；含 `DROP`/`RENAME` 等增量语句返回 `ERR_PG_SCHEMA_SNAPSHOT_INVALID` 并定位到第几条语句。
- 同一结构的不同写法会归一：`serial` ↔ 展开的序列 + `nextval` 默认值、内联主键/外键 ↔ `ALTER TABLE ADD CONSTRAINT`、类型别名（`int`/`integer`/`int4`、`timestamptz`）、`'x'` ↔ `'x'::text`、`IN (...)` ↔ `= ANY (ARRAY[...])`、`NOT IN` ↔ `<> ALL (...)`、`ILIKE` ↔ `~~*`、`BETWEEN` ↔ `>= AND <=`、`CURRENT_TIMESTAMP` ↔ `now()`、varchar/text 列比较时分析器补的 `(col)::text`、域列强制成基类型的 `(col)::numeric`、`ARRAY[...]::T[]` ↔ 元素带 cast 的 `ARRAY[...::T]`、identity 列的 `GENERATED ... AS IDENTITY` ↔ pg_dump 的 `ALTER COLUMN ... ADD GENERATED ... AS IDENTITY (SEQUENCE NAME ... START WITH ...)`、`INHERITS`/`PARTITION OF` 子表只列本地列 ↔ pg_dump 的 `CREATE TABLE ... INHERITS/ATTACH PARTITION` 形态、`NOT VALID`/`NO INHERIT`、排序规则名大小写（`"C"`）。因此手写快照与 pg_dump 导出可以直接对比。
- 未命名的约束按 PG 的默认名规则取名（`t_pkey`、`t_a_b_key`、`t_a_b_fkey`、`t_check`、`t_col_check`），用于删除时的 `DROP CONSTRAINT`。
- 同一对象在快照里定义两次（重复列、约束名、索引名、枚举标签）视为无效快照。
- 视图、函数/存储过程、触发器、行级安全（启用状态与策略）、注释**参与对比与对齐**（规则见下文专节）。不参与对比的对象——物化视图、权限/属主/安全标签（角色是集群级对象）、规则、组合/范围类型、操作符/转换/操作符类、文本搜索对象、FDW、发布/订阅、事件触发器等——列在响应的 `current_ignored`/`target_ignored` 中并给出告警；**这些对象不保证一致**。

## 执行计划

`changes` 按执行顺序排列，每条带 `object_kind`、`qualified_name`、`change`（create/alter/drop）、`risk`（safe/risky/destructive）、`transactional`、`sql`。顺序遵循依赖：扩展 → schema → 枚举追加 → 域 → 删注释 → 删触发器 → 删策略 → 关 RLS → 删视图（反依赖序）→ 删函数（反依赖序）→ 删外键 → 删索引 → 删其它约束 → 删表 → 删列 → 建序列 → 早期函数（快照里排在建表之前、被表默认值/生成列引用）→ 建表（分区父表先于子表）→ 列变更 → 加约束 → 建索引 → 加外键 → 建视图 → 建函数 → 建触发器 → 开 RLS → 建策略 → 注释 → 序列归属/选项 → 删序列 → 删域/枚举/扩展 → 删 schema。

- **破坏性语句（DROP 表/列/索引/约束/类型）照常生成并执行**，以 `risk=destructive` 标出；调用方应先审阅 diff 结果。
- PG 无法原地完成的差异（枚举标签删除/重排、分区键变更、给已有列加生成表达式）列为 `manual_reason`，不生成 SQL，核对结果 `converged=false`。
- `options.index_concurrently=true` 时 `CREATE/DROP INDEX` 加 `CONCURRENTLY`，放到 `concurrent_sql` 单独逐条执行。

### 视图 / 函数 / 触发器 / 行级安全 / 注释

| 对象 | 身份 | 变化 → 语句 | 风险 |
|---|---|---|---|
| 视图 | schema + name | 定义（按查询结构指纹比较，与 pg_dump 文本形态/空白无关）变化 → `CREATE OR REPLACE VIEW`；缺失/多余 → 建/删 | 变更 risky，删除 destructive |
| 函数 / 存储过程 | schema + name + 参数（模式, 类型）序列，支持重载 | 体或属性变化 → `CREATE OR REPLACE`；返回类型变化 → DROP 后重建；`COST`/`ROWS` 不参与比较 | 变更 risky，返回类型变化的 DROP 与删除为 destructive |
| 触发器 | 表 + name | 定义变化 → DROP + CREATE；仅启用状态变化 → `ALTER TABLE … ENABLE/DISABLE/ENABLE ALWAYS|REPLICA TRIGGER` | 定义重建 risky |
| 行级安全 | 表 | `ALTER TABLE … ENABLE/DISABLE/FORCE/NO FORCE ROW LEVEL SECURITY` | 开启/关闭 risky，FORCE 开启 risky |
| 策略 | 表 + name | 定义变化 → DROP + CREATE；缺失/多余 → 建/删 | 删除/重建 risky |
| 注释 | 对象关键字 + 限定名 | 文本变化或缺失 → `COMMENT ON … IS '…'`；多余 → `COMMENT ON … IS NULL` | safe |

视图、函数、触发器、策略的 `CREATE` 取快照里的语句原文（函数体、视图定义本来就是原文，解析已校验语法与归属）。视图体用查询结构指纹比较，手写快照与 pg_dump 形态的差异不会误报。`CONCURRENTLY` 索引上的注释排到索引建好之后执行。

## apply 的结果语义

- 事务组写入容器临时文件，由 `psql -1 -v ON_ERROR_STOP=1` 单事务执行；任一语句失败即整体回滚，响应 `applied=false`、`failure` 指向失败语句并带 PG 错误与 psql 行号。
- concurrent 组在事务提交后逐条执行，失败即停：`concurrent_executed` 列出已生效的语句，`concurrent_failure` 指出停止位置；此时 `applied=false` 但前面的事务组已经提交。
- 执行后自动重新导出并与目标快照核对：`verification.converged=true` 表示对齐范围内已一致；`false` 时 `remaining_changes` 列出未对齐项（含无法自动执行的人工项）。核对本身失败（如容器临时不可达）时 `verification` 为空，已提交的执行不受影响，调用方重新导出核对即可。
- `expected_plan_hash` 与本次重算的 `plan_hash` 不一致返回 `ERR_CONFLICT`，防止"看过的"与"执行的"不是同一份计划；提供 `lifecycle_id` 时拒绝已换代的应用。
- 执行超时（`RCODER_USERAPP_SCHEMA_APPLY_TIMEOUT_SECONDS`，默认 600 秒）或通道断连按 `ERR_OPERATION_OUTCOME_UNKNOWN` 返回：psql 可能仍在容器内运行，不要直接重试，先重新导出再 diff 对账。

## 部署时自动对齐

`POST /api/v1/userapp/{app_id}/start`（`/restart` 同构）带上 dev 阶段快照的 URL（`dev_schema_sql_url`），部署链会在**部署段完成之后、包内 `database/` SQL 之前**自动对齐 prod 库表结构：

```jsonc
{
  "url": "https://…/app.zip",                        // 可选：制品包；不带就是"普通启动 + 对齐"
  "dev_schema_sql_url": "https://…/dev-schema.sql",  // dev 阶段 pg_dump --schema-only 产物
  "schema_sync": { "strict": false, "allow_destructive": true, "index_concurrently": false, "database": "appdb" }
}
```

流程：**prod 容器内** `curl` 下载该 URL 到临时文件（初始请求与重定向均仅 http/https、限 `RCODER_USERAPP_SCHEMA_MAX_BYTES`（已知长度超限中途终止）、限时 `RCODER_USERAPP_SCHEMA_DOWNLOAD_TIMEOUT_SECONDS`）→ rcoder 先校验 dev 快照可解析 → 等 PG 就绪 → 导出 prod 当前快照 → diff → 执行 → 重新导出核对。rcoder 服务端不访问该 URL。下载、导出、执行全部经运行容器内常驻 file-server 的类型化 `pg-command` 接口下发（只传结构化参数，容器侧直接起进程、不经 shell，也不经 exec）。URL 可用 `POST /api/v1/userapp/db/dev/schema/export` 的 `data.sql` 落文件后托管到任意容器可达的 http(s) 地址得到。

执行通道：**dev** 与 **prod** 阶段都由 rcoder 调对应容器内 file-server 的类型化 `pg-command` 接口（只传结构化的 `psql`/`pg_dump`/下载/等待参数，容器侧直接起进程、不经 shell；容器内 `execute-command` 与 prod 侧 exec 通道均已下线）。两个阶段由同一份命令定义渲染，行为一致。

响应新增 `schema_sync` 报告（`None` = 未请求）：

| 字段 | 含义 |
|---|---|
| `skipped` | `no_changes`（已一致）/ `destructive_refused`（含破坏性变更且 `allow_destructive=false`） |
| `changes_total` / `destructive` / `manual_items` / `plan_hash` | 计划规模与指纹 |
| `applied` / `converged` | 是否全部执行成功；执行后核对是否一致（`null` = 未执行或核对导出失败） |
| `executed` / `failure` | 事务组已执行语句 / 回滚的失败语句（带 psql 行号与 PG 错误） |
| `concurrent_executed` / `concurrent_failure` | `CONCURRENTLY` 组逐条执行的结果与停止位置 |
| `stage` / `error_code` / `error` | 下载/解析/导出/计划/执行哪一步出错及原因 |

- **缺省不阻断**（`strict=false`）：对齐失败只体现在报告里，部署照常成功——与包内 `database/` SQL 的"失败不阻断"同契约。`strict=true` 时按阶段映射错误码让部署失败：下载 `ERR_PG_SCHEMA_DOWNLOAD_FAILED`、快照无效 `ERR_PG_SCHEMA_SNAPSHOT_INVALID`、语句失败 `ERR_PG_SCHEMA_APPLY_FAILED`、结果未知 `ERR_OPERATION_OUTCOME_UNKNOWN`。
- **破坏性 DDL 默认执行**（保证 prod 与 dev 一致）；自动链里想刹车就传 `allow_destructive=false`，计划含 `DROP` 时拒绝执行并在报告里列出。
- 与 `dev_schema_sql_url` 一起传的整请求参与幂等指纹：同 `request_id` 重放返回原结果，不会重复执行；结果未知（超时/断连）时下次部署重新导出即自动对账。
- 人工项（枚举标签删除等）只会让 `converged=false`，不算失败。
- **hot 模式**（`deploy_mode=hot`）同样对齐：容器不换，原地换应用并等到业务就绪后执行同一步骤（PG 不重启）。

### 包内 `database/` SQL 的结构语句默认不再执行

结构由对齐负责后，包内 `database/` 里的建表/建索引/改列/建视图/建函数/建触发器/RLS/注释等结构 DDL 就成了重复劳动（每次发布都重跑、依赖幂等写法、与 dev 的现状可能漂移）。新机制启用（带 `dev_schema_sql_url`）时，部署链会**过滤掉包内 SQL 里对齐已覆盖对象的结构语句**，只执行其余语句：

| 语句 | 处理 |
|---|---|
| 表/列/索引/约束/序列/枚举/域/扩展/schema/视图/函数/触发器/RLS/注释的 CREATE/ALTER，及其 DROP/RENAME | 过滤（结构由对齐从 dev 快照同步） |
| 数据语句（`INSERT`/`UPDATE`/`DELETE`/`COPY`/`TRUNCATE`）、会话/事务（`SET`/`BEGIN`/`COMMIT`）、`DO` 块 | 照常执行 |
| 集群级（`CREATE DATABASE`/`CREATE ROLE`…）、权限/属主、未纳入对齐的对象（物化视图、规则、组合类型、操作符、FDW、发布订阅…） | 照常执行 |
| 无法解析的语句 | **整文件按原文执行**并在报告里标注（不猜） |

`schema_sync` 选项：

| 字段 | 默认 | 含义 |
|---|---|---|
| `filter_database_sql` | `true` | 过滤对齐已覆盖对象的结构语句；`false` 恢复原机制 |
| `database_sql_fallback` | `false` | 对齐未收敛（失败或核对不一致）时回退为按原文执行；缺省**一律过滤**——此时 prod 不会从包内 SQL 得到结构，`sql_report` 与日志会显式标注 |

逐文件记录在 `StartAppResult.sql_report.filtered`：`file`、`mode`（`filtered` / `original`）、`reason`（回退或无法解析的原因）、`dropped`（被过滤语句的类型/对象名/行号/首行）、`unknown`。不带 `dev_schema_sql_url` 时两个字段无意义，包内 SQL 按原机制整体执行。

`ALTER TABLE` 多子命令混合了结构与非结构（如 `ADD COLUMN …, SET (fillfactor=70)`）时整条过滤，非结构部分随之丢失——报告按语句列出，执行前可核对。

## 已知限制

- 物化视图（schema-only 导出为 `WITH NO DATA`，重建会清空数据）、权限/属主/安全标签（角色是集群级对象，dev/prod 不同）、规则、组合/范围类型、操作符/转换/操作符类、文本搜索对象、FDW、发布/订阅、事件触发器不参与对比：快照里能正常解析并进入 `ignored`，不生成语句。函数 `COST`/`ROWS`、视图属主与权限同样不比较。
- 视图定义变化只能 `CREATE OR REPLACE`（列名/类型/顺序不变，可在末尾加列）；不满足时 PG 拒绝并整组回滚，需要先 DROP（从 dev 删除再重建后重新对齐）。函数返回类型变化是 DROP + CREATE：依赖它的视图/触发器要先处理，PG 报错即整组回滚。
- identity 列隐式序列的选项（`START WITH/INCREMENT BY/MINVALUE/MAXVALUE/CACHE/CYCLE`）参与对比与对齐；但序列**名字**不追踪（PG 默认命名 `<表>_<列>_seq`，显式改名不会被还原）。
- `ALTER TABLE ... ALTER COLUMN TYPE` 不生成 `USING`，加 `NOT NULL` 不走 `NOT VALID` 分步：大表可能锁久或因存量数据失败，失败即回滚并如实返回。
- 同一事务内既 `ALTER TYPE ... ADD VALUE` 又使用新标签（如新 CHECK 里引用）会被 PG 拒绝（"unsafe use of new value"），整份计划回滚；需要分两次对齐。
- `CURRENT_DATE`、`SIMILAR TO` 等被分析器改写成其它形态的表达式会以差异形式报出（宁可多报不漏报）。
- 不同小版本的 pg_dump 对分区子表有两种导出形态（`CREATE TABLE child PARTITION OF ...`，或 `CREATE TABLE child (...)` + `ALTER TABLE parent ATTACH PARTITION child ...`），两种形态都解析为同一结构。
- prod 环境与 dev 环境的 PG 大版本应一致（导出用的 `pg_dump` 来自目标容器自身）。
- dev 阶段的命令经开发容器的 file-server 入口代理转发，代理等上游响应头的上限默认 300 秒
  （`FILE_SERVER_UPSTREAM_TIMEOUT_SECS` 可调）。库表 apply 超过该上限会被代理截断，rcoder 侧按
  "结果未知"处理——容器内的 psql 仍会跑完，下次对齐重新导出即自动对账；大库建议先调大该环境变量。
