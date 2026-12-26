//! MySQL / MariaDB 专属说明句的英文：计划风险/阻断/步骤、读取与执行的错误、对象定义提示等只由这个引擎生成的中文句子。
//! 由 `EngineMeta::messages_en` 交给 `ddl::english`，先于共用句型查找；`{}` 等占位规则见 `ddl/english.rs`。

/// (中文句型, 英文句型)。同一前缀里更具体的句型排在前面。
pub(in crate::adapters) const MESSAGES_EN: &[(&str, &str)] = &[
    ("MySQL 要写成带括号的表达式 ({})。", "MySQL needs this written as a parenthesized expression ({0})."),
    ("列类型 {} 的当前时间默认值要写 {}（小数秒位数必须一致）。", "The current-time default for column type {0} must be written {1} (the fractional-second precision must match)."),
    (
        "TRUNCATE TABLE 会立即提交并把 AUTO_INCREMENT 重置到初始值，不触发 DELETE 触发器。",
        "TRUNCATE TABLE commits immediately and resets AUTO_INCREMENT to its initial value; DELETE triggers don't fire.",
    ),
    (
        "表 {} 使用 MyISAM，不支持外键。不会通过关闭检查来假装创建成功。",
        "Table {0} uses MyISAM, which doesn't support foreign keys. Checks are not turned off to pretend the creation succeeded.",
    ),
    (
        "这些语句逐条执行，失败即停。MySQL 与 MariaDB 会立即提交每条结构变更语句，中途失败不会撤销已经成功的语句，不能声称已经全部回滚。",
        "These statements run one at a time and stop at the first failure. MySQL and MariaDB commit each structure change immediately, so a failure midway doesn't undo the statements that already succeeded; nothing can be claimed as fully rolled back.",
    ),
    ("只改事件的启停状态，不改它的事件体。", "Only the event's enabled state changes; its body stays the same."),
    ("只有 MySQL 与 MariaDB 有事件（event）对象，这里不生成语句。", "Only MySQL and MariaDB have event objects, so no statement is generated here."),
    ("事件名无效。", "The event name is not valid."),
    (
        "服务器 event_scheduler 现在是关闭的：事件启用后仍然不会运行，这里不改服务器级调度器状态。",
        "event_scheduler is currently off on the server: the event still won't run after being enabled, and the server-level scheduler state is not changed here.",
    ),
    (
        "事件会按调度运行（服务器 event_scheduler 已打开）；本语句不改调度器状态。",
        "The event will run on its schedule (event_scheduler is on); this statement doesn't change the scheduler state.",
    ),
    (
        "没有读到 event_scheduler 的实际状态：启用的事件只有在它打开时才会运行，这里不改服务器级状态。",
        "The actual event_scheduler state could not be read: an enabled event runs only while it is on, and the server-level state is not changed here.",
    ),
    (
        "事件保存为停用状态，不会运行；这里不改服务器级 event_scheduler 状态。",
        "The event is saved disabled and will not run; the server-level event_scheduler state is not changed here.",
    ),
    (
        "ALTER EVENT 只改这个事件的定义与状态，不启动或停止服务器调度器。",
        "ALTER EVENT only changes this event's definition and state; it doesn't start or stop the server scheduler.",
    ),
    ("启用事件 {}", "Enable event {0}"),
    // 替换函数、存储过程、触发器与事件（object_rebuild.rs、object_ddl.rs）。
    ("没有读到会话设置", "The session settings could not be read"),
    ("沿用创建时的会话设置", "Use the session settings from creation"),
    ("按原定义重新创建", "Create again from the original definition"),
    // 步骤名。
    ("删除旧函数 {}", "Drop the old function {0}"),
    ("创建新函数", "Create the new function"),
    ("替换函数 {}", "Replace function {0}"),
    ("创建函数 {}", "Create function {0}"),
    ("删除函数 {}", "Drop function {0}"),
    ("删除旧存储过程 {}", "Drop the old procedure {0}"),
    ("创建新存储过程", "Create the new procedure"),
    ("替换存储过程 {}", "Replace procedure {0}"),
    ("创建存储过程 {}", "Create procedure {0}"),
    ("删除存储过程 {}", "Drop procedure {0}"),
    ("删除旧触发器 {}", "Drop the old trigger {0}"),
    ("创建新触发器", "Create the new trigger"),
    ("替换触发器 {}", "Replace trigger {0}"),
    ("创建触发器 {}", "Create trigger {0}"),
    ("删除触发器 {}", "Drop trigger {0}"),
    ("创建事件 {}", "Create event {0}"),
    ("修改事件 {}", "Alter event {0}"),
    ("删除事件 {}", "Drop event {0}"),
    (
        "定义里有非 ASCII 文字，创建时的客户端字符集 {} 会改记成 {}，文字本身不变。",
        "The definition contains non-ASCII text, so the recorded client character set changes from {0} to {1}; the text itself stays the same.",
    ),
    (
        "创建之后库的默认排序规则从 {} 改成了 {}，重建的对象会记下新的。",
        "The database's default collation changed from {0} to {1} after creation; the rebuilt object records the new one.",
    ),
    (
        "服务器开着二进制日志，而且 log_bin_trust_function_creators 是关闭的：当前账号 {} 没有 SUPER 权限，{} 删掉之后建不回来，所以没有生成语句。",
        "Binary logging is on and log_bin_trust_function_creators is off: the current account {0} lacks SUPER, so {1} could not be created again after being dropped. No statement was generated.",
    ),
    (
        "服务器开着二进制日志，而且 log_bin_trust_function_creators 是关闭的：{} 没有声明 DETERMINISTIC、NO SQL 或 READS SQL DATA，删掉之后建不回来，所以没有生成语句。可以先用 ALTER FUNCTION 补上符合实际的特性，或者请管理员打开这个变量。",
        "Binary logging is on and log_bin_trust_function_creators is off: {0} declares none of DETERMINISTIC, NO SQL or READS SQL DATA, so it could not be created again after being dropped. No statement was generated. Declare the characteristic that applies with ALTER FUNCTION first, or ask an administrator to turn the variable on.",
    ),
    (
        "当前账号 {} 在这个库上没有 {} 权限，改不了 {}，没有生成语句。",
        "The current account {0} lacks the {1} privilege on this database and can't change {2}, so no statement was generated.",
    ),
    (
        "{} 的 DEFINER 是 {}，当前账号 {} 没有以别人的身份创建对象的权限（SET_ANY_DEFINER 或 SUPER），改了会丢掉原来的定义者，所以没有生成语句。",
        "The DEFINER of {0} is {1}, and the current account {2} may not create objects as someone else (SET_ANY_DEFINER or SUPER). Changing it would lose the original definer, so no statement was generated.",
    ),
    (
        "DEFINER、特性、创建时的 sql_mode 与字符集按读回值保留；执行权限仍由服务器判定。",
        "DEFINER, characteristics, and the sql_mode and character sets from creation are kept as read; the server still decides who may run it.",
    ),
    (
        "替换{}会先删除再创建：两步之间失败时原{}已经不存在，不能声称整体回滚。新定义被拒绝时会自动按原定义重新创建一次。",
        "Replacing drops first and then creates: if it fails in between, the original is already gone and nothing can be claimed as rolled back. If the new definition is rejected, the original is created again automatically, once.",
    ),
    (
        "用一条 CREATE OR REPLACE 替换{}；新定义被拒绝时会核对原{}还在不在，不在就按原定义重新创建一次。",
        "Replaced with a single CREATE OR REPLACE; if the new definition is rejected, the original is checked and, if gone, created again once from its original definition.",
    ),
    ("停用事件 {}", "Disable event {0}"),
    ("读不到事件 {}：{}", "Event {0} could not be read: {1}"),
    ("找不到事件 {}。", "Event {0} was not found."),
    ("没有读到建表语句", "The CREATE TABLE statement could not be read"),
    ("MariaDB 没有独立的枚举或域", "MariaDB has no separate enums or domains"),
    ("MySQL 没有独立的序列、枚举或域", "MySQL has no separate sequences, enums or domains"),
    ("只有表、视图、函数、存储过程、触发器和事件可以读取只读定义", "Only tables, views, functions, stored procedures, triggers and events have a read-only definition"),
    ("元数据列缺失", "A metadata column is missing"),
    // 例程定义被服务器隐藏或找不到（routine_definition.rs）。
    (
        "当前账号 {} 不是例程 {} 的定义者 {}，且缺少 SHOW_ROUTINE 权限（MySQL 8.0.20+）或全局 SELECT 权限，服务器不返回定义。可以请管理员执行：{}",
        "The current account {0} is not the definer {2} of routine {1} and lacks the SHOW_ROUTINE privilege (MySQL 8.0.20+) or global SELECT, so the server hides the definition. An administrator can run: {3}",
    ),
    (
        "当前账号 {} 不是例程 {} 的定义者，且缺少 SHOW_ROUTINE 权限（MySQL 8.0.20+）或全局 SELECT 权限，服务器不返回定义。可以请管理员执行：{}",
        "The current account {0} is not the definer of routine {1} and lacks the SHOW_ROUTINE privilege (MySQL 8.0.20+) or global SELECT, so the server hides the definition. An administrator can run: {2}",
    ),
    (
        "当前账号 {} 不是例程 {} 的定义者 {}，且没有 mysql.proc 的 SELECT 权限，服务器不返回定义。可以请管理员执行：{}",
        "The current account {0} is not the definer {2} of routine {1} and has no SELECT on mysql.proc, so the server hides the definition. An administrator can run: {3}",
    ),
    (
        "当前账号 {} 不是例程 {} 的定义者，且没有 mysql.proc 的 SELECT 权限，服务器不返回定义。可以请管理员执行：{}",
        "The current account {0} is not the definer of routine {1} and has no SELECT on mysql.proc, so the server hides the definition. An administrator can run: {2}",
    ),
    ("找不到例程 {}（当前账号 {} 也可能对它没有任何权限）。", "Routine {0} was not found (the current account {1} may also have no privileges on it)."),
];

/// 重建定义“未包含”清单里这个引擎专属的项。
pub(in crate::adapters) const MISSING_ITEMS_EN: &[(&str, &str)] = &[];
