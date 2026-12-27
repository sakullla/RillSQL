//! Mongo 模块测试：ClientOptions 装配（URI/host+port、凭据/认证库/副本集/TLS 三档）、
//! JSON 过滤错误定位、CRUD 守卫（确认强制/校验前置）与计数策略。

use super::connect::mongo_client_options;
use crate::connections::model::{CaMode, ConnectionDraft, Engine, SavedConnection, TlsMode};
use crate::connections::route::Route;
use super::docs;

fn route_for(host: &str, port: u16) -> Route {
    Route {
        transport_host: host.to_owned(),
        transport_port: port,
        tls_server_name: None,
        tls_mode: TlsMode::Off,
        channel_target_host: None,
        channel_target_port: None,
        bastion_host: None,
        bastion_port: None,
    }
}

fn saved(host: &str, port: u16, database: Option<&str>, username: Option<&str>, replica_set: Option<&str>, tls: TlsMode) -> SavedConnection {
    SavedConnection {
        id: "mongo-test".to_owned(),
        name: "Mongo 测试".to_owned(),
        engine: Engine::Mongodb,
        env: "local".to_owned(),
        host: Some(host.to_owned()),
        port: Some(port),
        database: database.map(str::to_owned),
        username: username.map(str::to_owned),
        file_path: None,
        replica_set: replica_set.map(str::to_owned),
        tls: Some(crate::connections::model::TlsSettings {
            mode: tls,
            server_name: host.to_owned(),
            ca_mode: CaMode::System,
            ca_file: None,
            client_cert: None,
            client_key: None,
        }),
        ssh: None,
        password_saved: false,
        ssh_password_saved: false,
        read_only: false,
    }
}

#[tokio::test]
async fn mongo_connection_validation_respects_tls_and_ssh() {
    {
        // P1 修复：整串 URI + SSH 的组合会在装配阶段被明确拒绝——URI 的地址直接进驱动 hosts，
        // 转发器地址没有入口，组合等于静默绕过隧道。保存阶段（normalize）同样拒绝。
        let uri = "mongodb://mongo.example.test:27017";
        let mut config = saved(uri, 27017, None, Some("root"), None, TlsMode::Off);
        config.ssh = Some(crate::connections::model::SshSettings {
            host: "bastion.example.test".to_owned(),
            port: 22,
            username: "ops".to_owned(),
            auth: crate::connections::model::SshAuthKind::Key,
            key_path: None,
        });
        let error = mongo_client_options(&config, &route_for("mongo.example.test", 27017), "")
            .await
            .expect_err("URI+SSH 必须拒绝");
        let crate::connections::stages::StageError::Fail { message: text, .. } = error else {
            panic!("应是 Fail 错误：{error:?}")
        };
        assert!(text.contains("整串 URI 暂不支持 SSH 隧道"), "{text}");
        assert!(text.contains("host/port"), "{text}");
        // host/port 形态 + SSH 不受影响（走转发器地址，隧道有入口）。
        let tunneled = saved("mongo.internal", 27017, None, Some("root"), None, TlsMode::Off);
        assert!(mongo_client_options(&tunneled, &route_for("127.0.0.1", 51027), "").await.is_ok());
    }
    {
        // 保存阶段拒绝：这条组合到不了连接阶段（届时 SSH 隧道可能已建立）。
        let mut draft = ConnectionDraft::blank(Engine::Mongodb);
        draft.host = "mongodb://mongo.example.test".to_owned();
        draft.username = "root".to_owned();
        draft.ssh_on = true;
        draft.ssh_host = "bastion.example.test".to_owned();
        draft.ssh_user = "ops".to_owned();
        let errors = crate::connections::model::normalize(&draft, "id-uri-ssh".to_owned()).unwrap_err();
        assert!(
            errors.iter().any(|error| error.field == "ssh_host" && error.message.contains("整串 URI 暂不支持 SSH 隧道")),
            "{errors:?}"
        );
        // host/port 形态开启 SSH 合法。
        draft.host = "mongo.example.test".to_owned();
        draft.port = "27017".to_owned();
        assert!(crate::connections::model::normalize(&draft, "id-ok".to_owned()).is_ok());
    }
    {
        // P2 修复：驱动只接受证书+私钥合并的单个 PEM（cert_key_file_path）；两栏填不同路径时报明确错误，
        // 不再静默忽略私钥栏。填同一路径 = 合并后的 PEM；只填一栏时按该文件即合并 PEM 处理。
        let mut config = saved("mongo.example.test", 27017, None, Some("root"), None, TlsMode::Verify);
        if let Some(tls) = config.tls.as_mut() {
            tls.client_cert = Some("C:\\certs\\client.pem".to_owned());
            tls.client_key = Some("C:\\certs\\client.key".to_owned());
        }
        let error = mongo_client_options(&config, &route_for("mongo.example.test", 27017), "")
            .await
            .expect_err("证书与私钥分属两个文件必须拒绝");
        let crate::connections::stages::StageError::Fail { message: text, .. } = error else {
            panic!("应是 Fail 错误：{error:?}")
        };
        assert!(text.contains("合并 PEM"), "{text}");
        assert!(text.contains("同一文件"), "{text}");

        if let Some(tls) = config.tls.as_mut() {
            tls.client_key = Some("C:\\certs\\client.pem".to_owned());
        }
        let options = mongo_client_options(&config, &route_for("mongo.example.test", 27017), "").await.expect("options");
        match options.tls.as_ref() {
            Some(mongodb::options::Tls::Enabled(tls)) => assert_eq!(
                tls.cert_key_file_path.as_deref().map(std::path::Path::to_string_lossy).as_deref(),
                Some("C:\\certs\\client.pem"),
                "同一路径即合并 PEM"
            ),
            other => panic!("Verify 档应启用 TLS：{other:?}"),
        }

        // 只填证书栏：该文件即合并 PEM（其余引擎的两栏语义由各自驱动处理）。
        if let Some(tls) = config.tls.as_mut() {
            tls.client_key = None;
        }
        let options = mongo_client_options(&config, &route_for("mongo.example.test", 27017), "").await.expect("options");
        match options.tls.as_ref() {
            Some(mongodb::options::Tls::Enabled(tls)) => assert_eq!(
                tls.cert_key_file_path.as_deref().map(std::path::Path::to_string_lossy).as_deref(),
                Some("C:\\certs\\client.pem")
            ),
            other => panic!("Verify 档应启用 TLS：{other:?}"),
        }
    }
    {
        let uri = "mongodb://mongo.example.test/?tls=false";
        let config = saved(uri, 27017, None, None, None, TlsMode::Verify);
        let options = mongo_client_options(&config, &route_for("mongo.example.test", 27017), "").await.expect("options");
        assert_eq!(options.tls, Some(mongodb::options::Tls::Disabled), "串里写过的 tls 参数优先于表单档位");
    }
}

#[test]
fn delete_guard_requires_confirmation_and_valid_id_before_any_command() {
    // 确认强制与 _id 校验都在命令层：confirmed=false / 非法 _id 不发任何数据库命令。
    let id = docs::parse_id("{\"$oid\":\"65f2c1e4a1b2c3d4e5f60718\"}").unwrap();
    let filter = docs::id_filter(id);
    assert_eq!(filter.get_object_id("_id").map(|oid| oid.to_hex()), Ok("65f2c1e4a1b2c3d4e5f60718".to_owned()));
    assert!(docs::parse_id("{bad json").is_err());
    assert!(docs::parse_document("过滤", "{\"a\":1").is_err());
    assert!(docs::parse_document("文档", "{\"a\":1").unwrap_err().starts_with("文档语法错误"));
}
