use std::{collections::VecDeque, net::Ipv4Addr};

use super::*;
use crate::error::Result;

struct DummyRelayConnObserver {
    turn_server_addr: String,
    username: Username,
    realm: Realm,
    replies: VecDeque<Message>,
    transactions: usize,
}

#[async_trait]
impl RelayConnObserver for DummyRelayConnObserver {
    fn turn_server_addr(&self) -> String {
        self.turn_server_addr.clone()
    }

    fn username(&self) -> Username {
        self.username.clone()
    }

    fn realm(&self) -> Realm {
        self.realm.clone()
    }

    async fn write_to(&self, _data: &[u8], _to: &str) -> std::result::Result<usize, util::Error> {
        Ok(0)
    }

    async fn perform_transaction(
        &mut self,
        _msg: &Message,
        _to: &str,
        _dont_wait: bool,
    ) -> Result<TransactionResult> {
        self.transactions += 1;
        let msg = self.replies.pop_front().ok_or(Error::ErrFakeErr)?;
        Ok(TransactionResult { msg, ..Default::default() })
    }
}

#[tokio::test]
async fn test_relay_conn() -> Result<()> {
    let obs = DummyRelayConnObserver {
        turn_server_addr: String::new(),
        username: Username::new(ATTR_USERNAME, "username".to_owned()),
        realm: Realm::new(ATTR_REALM, "realm".to_owned()),
        replies: VecDeque::new(),
        transactions: 0,
    };

    let (_read_ch_tx, read_ch_rx) = mpsc::channel(100);

    let config = RelayConnConfig {
        relayed_addr: SocketAddr::new(Ipv4Addr::new(0, 0, 0, 0).into(), 0),
        integrity: MessageIntegrity::default(),
        nonce: Nonce::new(ATTR_NONCE, "nonce".to_owned()),
        lifetime: Duration::from_secs(0),
        binding_mgr: Arc::new(Mutex::new(BindingManager::new())),
        read_ch_rx: Arc::new(Mutex::new(read_ch_rx)),
    };

    let rc = RelayConn::new(Arc::new(Mutex::new(obs)), config).await;

    let rci = rc.relay_conn.lock().await;
    let (bind_addr, bind_number) = {
        let mut bm = rci.binding_mgr.lock().await;
        let b = bm
            .create(SocketAddr::new(Ipv4Addr::new(127, 0, 0, 1).into(), 1234))
            .unwrap();
        (b.addr, b.number)
    };

    //let binding_mgr = Arc::clone(&rci.binding_mgr);
    let rc_obs = Arc::clone(&rci.obs);
    let nonce = rci.nonce.clone();
    let integrity = rci.integrity.clone();

    if let Err(err) =
        RelayConnInternal::bind(rc_obs, bind_addr, bind_number, nonce, integrity).await
    {
        assert!(Error::ErrUnexpectedResponse != err);
    } else {
        panic!("should fail");
    }

    Ok(())
}

#[tokio::test]
async fn refresh_retries_only_a_stale_nonce() -> Result<()> {
    for (timer, method) in [
        (TimerIdRefresh::Perms, METHOD_CREATE_PERMISSION),
        (TimerIdRefresh::Alloc, METHOD_REFRESH),
    ] {
        for stale in 0..=3 {
            let mut replies = VecDeque::new();
            for _ in 0..stale {
                let mut msg = Message::new();
                msg.build(&[
                    Box::new(MessageType::new(method, CLASS_ERROR_RESPONSE)),
                    Box::new(CODE_STALE_NONCE),
                    Box::new(Nonce::new(ATTR_NONCE, "new nonce".into())),
                ])?;
                replies.push_back(msg);
            }
            let mut success = Message::new();
            success.build(&[
                Box::new(MessageType::new(method, CLASS_SUCCESS_RESPONSE)),
                Box::new(proto::lifetime::Lifetime(Duration::from_secs(600))),
            ])?;
            replies.push_back(success);
            let obs = Arc::new(Mutex::new(DummyRelayConnObserver {
                turn_server_addr: "127.0.0.1:3478".into(),
                username: Username::new(ATTR_USERNAME, "test".into()),
                realm: Realm::new(ATTR_REALM, "test".into()),
                replies,
                transactions: 0,
            }));
            let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, 1234));
            let mut conn = RelayConnInternal::new(obs.clone(), RelayConnConfig {
                relayed_addr: addr,
                integrity: MessageIntegrity::default(),
                nonce: Nonce::new(ATTR_NONCE, "initial nonce".into()),
                lifetime: Duration::from_secs(600),
                binding_mgr: Arc::new(Mutex::new(BindingManager::new())),
                read_ch_rx: Arc::new(Mutex::new(mpsc::channel(1).1)),
            });
            conn.perm_map.insert(&addr, Arc::new(Permission::default()));
            conn.on_timeout(timer).await;
            assert_eq!(obs.lock().await.transactions, (stale + 1).min(3));
        }
    }
    Ok(())
}
