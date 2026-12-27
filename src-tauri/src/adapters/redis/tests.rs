//! Redis 专项模块的纯逻辑测试：SCAN/值读取/TTL 命令组装、RESP 结构化分类、危险命令确认语义。
//! 不依赖 docker；真库全流程（含密码认证/SCAN 实际游标推进）由 docker 夹具人工/集成验证。

use super::exec::{
command_risk, expand_command, guard_command, guard_invocation, invocation_word,
    read_only_invocation, CommandRisk, BLOCKED_COMMANDS, DANGEROUS_COMMANDS, READ_ONLY_COMMANDS,
};
use super::keys::{
prepare_mutation, RedisInitialValue, RedisMutation,
};

#[test]
fn redis_command_classification_and_confirmation() {
    {
        assert_eq!(command_risk("KEYS"), CommandRisk::Blocked);
        assert_eq!(command_risk("keys"), CommandRisk::Blocked);
        for word in [
            "DEL", "UNLINK", "FLUSHDB", "FLUSHALL", "RENAME", "EXPIRE", "PERSIST", "SET", "HSET", "LPOP", "RPOP", "SPOP", "ZREM", "XADD", "SHUTDOWN",
        ] {
            assert_eq!(command_risk(word), CommandRisk::Dangerous, "{word} 应为写删类");
        }
        for word in ["GET", "HGETALL", "LRANGE", "SMEMBERS", "ZRANGE", "XRANGE", "SCAN", "TYPE", "TTL", "PTTL", "DBSIZE", "INFO", "PING", "CONFIG"] {
            assert_eq!(command_risk(word), CommandRisk::Readonly, "{word} 应为只读直通");
        }
        assert_eq!(command_risk("CONFIG SET"), CommandRisk::Dangerous);
        assert_eq!(command_risk("ACL SETUSER"), CommandRisk::Dangerous);
        assert_eq!(command_risk("SCRIPT FLUSH"), CommandRisk::Dangerous);
        assert_eq!(command_risk("CLIENT KILL"), CommandRisk::Dangerous);
        assert_eq!(invocation_word("CONFIG", &["SET".into(), "save".into()]), "CONFIG SET");
        assert_eq!(expand_command("CONFIG SET", &["save".into()]).0, "CONFIG");
    }
    {
        // KEYS 无论确认与否都拒绝（禁全量扫描）。
        assert!(guard_command("KEYS", false).is_err());
        assert!(guard_command("keys", true).is_err());
        // 写删类：未确认拒绝，确认后放行。
        let denied = guard_command("FLUSHDB", false).unwrap_err();
        assert!(denied.contains("确认"), "拒绝原因要说明需要确认：{denied}");
        assert!(guard_command("FLUSHDB", true).is_ok());
        assert!(guard_command("DEL", false).is_err());
        assert!(guard_command("del", true).is_ok());
        // 只读直通不需要确认。CONFIG 单独出现仍是只读；CONFIG SET 即使拆成两个词也要确认。
        assert!(guard_command("GET", false).is_ok());
        assert!(guard_command("CONFIG", false).is_ok());
        assert!(guard_invocation("CONFIG", &["SET".into(), "save".into()], false).is_err());
        assert!(guard_invocation("CONFIG", &["SET".into(), "save".into()], true).is_ok());
        assert!(guard_command("CONFIG SET", false).is_err());
        assert!(guard_command("KEYS *", true).is_err());
    }
    {
        for word in ["SLOWLOG RESET", "CONFIG RESETSTAT", "CONFIG REWRITE", "CLIENT KILL", "FLUSHALL", "FLUSHDB", "CLUSTER RESET", "CLUSTER FAILOVER", "SCRIPT KILL", "JSON.SET", "JSON.DEL"] {
            assert_eq!(command_risk(word), CommandRisk::Dangerous, "{word}");
        }
        for word in ["SLOWLOG GET", "CLIENT LIST", "CLUSTER NODES", "INFO", "MEMORY USAGE", "JSON.GET", "PUBLISH"] {
            assert_eq!(command_risk(word), CommandRisk::Readonly, "{word}");
        }
        // 拆开的两个词也按危险命令处理。
        assert!(guard_invocation("SLOWLOG", &["RESET".into()], false).is_err());
        assert!(guard_invocation("CONFIG", &["RESETSTAT".into()], false).is_err());
        assert!(guard_invocation("CLIENT", &["KILL".into(), "ID".into(), "7".into()], false).is_err());
        assert!(guard_invocation("CLIENT", &["KILL".into(), "ID".into(), "7".into()], true).is_ok());
        assert!(guard_invocation("SLOWLOG", &["GET".into()], false).is_ok());
    }
    {
        for name in READ_ONLY_COMMANDS {
            assert!(!DANGEROUS_COMMANDS.contains(name), "{name} 已在写删类清单里，不能进只读白名单");
            assert!(!BLOCKED_COMMANDS.contains(name), "{name} 已被无条件禁用");
            assert_eq!(command_risk(name), CommandRisk::Readonly, "{name} 的现有确认分级不变");
        }
        // 明确的读取命令放行（单词与双词写法都认）。
        for (word, args) in [
            ("GET", vec!["user:1"]),
            ("get", vec!["user:1"]),
            ("HGETALL", vec!["h"]),
            ("ZRANGEBYSCORE", vec!["z", "0", "10"]),
            ("SCAN", vec!["0"]),
            ("INFO", vec!["keyspace"]),
            ("JSON.GET", vec!["doc"]),
            ("CONFIG", vec!["GET", "maxmemory"]),
            ("CONFIG GET", vec!["maxmemory"]),
            ("CLIENT", vec!["LIST"]),
            ("MEMORY", vec!["USAGE", "user:1"]),
            ("SLOWLOG", vec!["GET"]),
            ("COMMAND", vec![]),
            ("COMMAND", vec!["DOCS"]),
        ] {
            let owned: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
            assert!(read_only_invocation(word, &owned), "{word} {args:?} 应当放行");
        }
        // 写删类、禁用类与认不出的命令一律拦截：子命令不能靠第一个词混过去。
        for (word, args) in [
            ("SET", vec!["a", "b"]),
            ("DEL", vec!["a"]),
            ("GETDEL", vec!["a"]),
            ("SORT", vec!["a"]),
            ("SINTERCARD", vec!["2", "a", "b"]),
            ("EXPIRETIME", vec!["a"]),
            ("OBJECT", vec!["ENCODING", "a"]),
            ("BITFIELD_RO", vec!["a"]),
            ("CONFIG", vec!["SET", "maxmemory", "1"]),
            ("CONFIG SET", vec!["maxmemory", "1"]),
            ("CLIENT", vec!["KILL", "ID", "7"]),
            ("MEMORY", vec!["PURGE"]),
            ("SLOWLOG", vec!["RESET"]),
            ("CLUSTER", vec!["FAILOVER"]),
            ("SCRIPT", vec!["FLUSH"]),
            ("ACL", vec!["SETUSER", "app"]),
            ("XINFO", vec!["HELP"]),
            ("FUNCTION", vec!["DELETE", "f"]),
            ("ZUNION", vec!["2", "a", "b", "STORE", "dst"]),
            ("KEYS", vec!["*"]),
            ("SOMETHINGNEW", vec![]),
            ("", vec![]),
        ] {
            let owned: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
            assert!(!read_only_invocation(word, &owned), "{word} {args:?} 应当按拦截处理");
        }
    }
}

#[test]
fn mutation_refuses_unconfirmed_writes_and_preserves_ttl() {
    let string_set = RedisMutation::SetString { key: "user:1".into(), value: "林夏".into() };
    let denied = prepare_mutation(&string_set, false).unwrap_err();
    assert!(denied.contains("确认"), "{denied}");
    let plan = prepare_mutation(&string_set, true).unwrap();
    assert!(plan.exists_key.is_none());
    assert_eq!(plan.steps[0].word, "SET");
    assert_eq!(plan.steps[0].args, vec!["user:1", "林夏", "KEEPTTL"]);
    assert!(plan.steps.iter().all(|step| !step.word.eq_ignore_ascii_case("KEYS")));

    let ttl = RedisMutation::SetTtl { key: "user:1".into(), seconds: Some(30) };
    assert!(prepare_mutation(&ttl, false).is_err());
    let ttl_plan = prepare_mutation(&ttl, true).unwrap();
    assert_eq!(ttl_plan.steps[0].word, "EXPIRE");
    let persist = prepare_mutation(&RedisMutation::SetTtl { key: "user:1".into(), seconds: None }, true).unwrap();
    assert_eq!(persist.steps[0].word, "PERSIST");

    let created = RedisMutation::CreateKey {
        key: "rank".into(),
        ttl_secs: Some(15),
        overwrite: false,
        initial: RedisInitialValue::ZSet { score: 1.5, member: "张伟".into() },
    };
    let created = prepare_mutation(&created, true).unwrap();
    assert_eq!(created.exists_key.as_deref(), Some("rank"));
    assert!(!created.overwrite);
    assert_eq!(created.steps[0].word, "ZADD");
    assert_eq!(created.steps[1].word, "EXPIRE");
    assert!(created.steps.iter().all(|step| !step.word.eq_ignore_ascii_case("KEYS")));

    let bad_score = RedisMutation::ZSetAdd { key: "rank".into(), score: f64::NAN, member: "张伟".into() };
    assert!(prepare_mutation(&bad_score, true).is_err(), "非法分值即使确认也不能生成写计划");
    let stream = RedisMutation::StreamAdd { key: "events".into(), id: String::new(), fields: Vec::new() };
    assert!(prepare_mutation(&stream, true).is_err());
    for mutation in [
        RedisMutation::HashSet { key: "h".into(), field: "f".into(), value: "v".into() },
        RedisMutation::HashDel { key: "h".into(), fields: vec!["f".into()] },
        RedisMutation::ListPush { key: "l".into(), head: true, value: "a".into() },
        RedisMutation::ListSet { key: "l".into(), index: 0, value: "a".into() },
        RedisMutation::ListRem { key: "l".into(), count: 1, value: "a".into() },
        RedisMutation::SetAdd { key: "s".into(), member: "a".into() },
        RedisMutation::SetRem { key: "s".into(), member: "a".into() },
        RedisMutation::ZSetRem { key: "z".into(), member: "a".into() },
        RedisMutation::StreamDel { key: "e".into(), id: "1-0".into() },
    ] {
        assert!(prepare_mutation(&mutation, false).is_err(), "{mutation:?}");
        let plan = prepare_mutation(&mutation, true).unwrap();
        assert!(plan.steps.iter().all(|step| !step.word.eq_ignore_ascii_case("KEYS")));
    }
}
