//! Signing in with more to try than a server stands to refuse: how often it's asked, and in
//! what order. The server and the agent are these tests' own, so they run anywhere.
//! `tests/ssh_tunnel.rs` does the same with OpenSSH's.

use russh::keys::agent::{Constraint, server as agent_server};
use russh::keys::ssh_key::private::Ed25519Keypair;
use russh::server::{self, Auth, PublicKeyOffer, VerifiedPublicKey};
use russh::{MethodKind, MethodSet};

use super::*;

const PASSWORD: &str = "right";

#[derive(Clone, Copy, PartialEq)]
enum HangsUp {
    /// In place of the last refusal, as OpenSSH does.
    Instead,
    /// After it, on whatever's asked next, as servers written in Go do.
    After,
}

#[derive(Clone)]
struct Rules {
    /// The key it takes, if any.
    key: Option<u8>,
    /// Whether the password's wanted after the key, and not before it.
    both: bool,
    /// How many refusals it stands on one connection.
    stands: usize,
    hangs_up: HangsUp,
    /// How many connections it takes, one after another.
    connections: usize,
    /// Whether the second connection meets another server, with a key of its own.
    replaced: bool,
}

/// OpenSSH as it comes: it hangs up at the sixth refusal.
const OPENSSH: Rules =
    Rules { key: None, both: false, stands: 6, hangs_up: HangsUp::Instead, connections: 9, replaced: false };

/// What was asked on each connection: a key by its number, or the password.
type Asked = Arc<Mutex<Vec<Vec<String>>>>;

struct Visit {
    rules: Rules,
    asked: Asked,
    refused: usize,
    has_key: bool,
}

impl Visit {
    fn note(&self, what: String) {
        self.asked.lock().unwrap().last_mut().unwrap().push(what);
    }

    fn refuse(&mut self) -> Result<Auth, Error> {
        self.refused += 1;
        if self.rules.hangs_up == HangsUp::Instead && self.refused == self.rules.stands {
            return Err(Error::Disconnect);
        }
        Ok(Auth::reject())
    }
}

impl server::Handler for Visit {
    type Error = Error;

    async fn auth_publickey_offered(&mut self, _: &str, offer: PublicKeyOffer<'_>) -> Result<Auth, Error> {
        let number = (0..=u8::MAX).find(|n| key(*n).public_key().key_data() == offer.public_key.key_data());
        self.note(number.unwrap().to_string());
        if number == self.rules.key && !self.has_key { Ok(Auth::Accept) } else { self.refuse() }
    }

    async fn auth_publickey(&mut self, _: &str, _: VerifiedPublicKey<'_>) -> Result<Auth, Error> {
        if !self.rules.both {
            return Ok(Auth::Accept);
        }
        self.has_key = true;
        let then = MethodSet::from([MethodKind::Password].as_slice());
        Ok(Auth::Reject { proceed_with_methods: Some(then), partial_success: true })
    }

    async fn auth_password(&mut self, _: &str, password: &str) -> Result<Auth, Error> {
        self.note("password".to_owned());
        let now = !self.rules.both || self.has_key;
        if password == PASSWORD && now { Ok(Auth::Accept) } else { self.refuse() }
    }
}

fn key(number: u8) -> PrivateKey {
    PrivateKey::from(Ed25519Keypair::from_seed(&[number; 32]))
}

fn files(numbers: impl IntoIterator<Item = u8>) -> VecDeque<Key> {
    numbers.into_iter().map(|n| Key::File(Arc::new(key(n)))).collect()
}

/// An agent that holds these keys, and signs with those it isn't asked to confirm.
async fn agent_with(sure: &[u8], unsure: &[u8]) -> Agent {
    #[derive(Clone)]
    struct SaysNo;
    impl agent_server::Agent for SaysNo {
        fn confirm(self, _: Arc<PrivateKey>) -> Box<dyn Future<Output = (Self, bool)> + Unpin + Send> {
            Box::new(std::future::ready((self, false)))
        }
    }
    let (ours, its) = tokio::io::duplex(64 * 1024);
    let once = futures_util::stream::iter([Ok(its)]);
    tokio::spawn(agent_server::serve(once, SaysNo));
    let mut agent = AgentClient::connect(ours).dynamic();
    for n in sure {
        agent.add_identity(&key(*n), &[]).await.unwrap();
    }
    for n in unsure {
        agent.add_identity(&key(*n), &[Constraint::Confirm]).await.unwrap();
    }
    agent
}

/// Signs in on a server with these rules. What came of it, and what the server was asked.
async fn sign_in(
    rules: &Rules,
    agent: Option<Agent>,
    keys: VecDeque<Key>,
    password: Option<&str>,
) -> (Result<(), Failure>, Vec<Vec<String>>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let asked = Asked::default();
    let serving = {
        let (rules, asked) = (rules.clone(), asked.clone());
        tokio::spawn(async move {
            for n in 0..rules.connections {
                let Ok((stream, _)) = listener.accept().await else { return };
                asked.lock().unwrap().push(Vec::new());
                let config = server::Config {
                    keys: vec![key(if rules.replaced && n > 0 { 201 } else { 200 })],
                    auth_rejection_time: Duration::ZERO,
                    max_auth_attempts: if rules.hangs_up == HangsUp::After { rules.stands } else { 0 },
                    ..Default::default()
                };
                let visit = Visit { rules: rules.clone(), asked: asked.clone(), refused: 0, has_key: false };
                tokio::spawn(async move {
                    if let Ok(session) = server::run_stream(Arc::new(config), stream, visit).await {
                        let _ = session.await;
                    }
                });
            }
        })
    };
    let route = Route {
        ssh: SshSettings {
            enabled: true,
            host: "127.0.0.1".to_owned(),
            port,
            trusted_key: key(200).public_key().fingerprint(HashAlg::Sha256).to_string(),
            ..Default::default()
        },
        secret: None,
        database: ("db".to_owned(), 5432),
        limit: Duration::from_secs(20),
    };
    let ssh = route.connect().await.unwrap_or_else(|f| panic!("{f:?}"));
    let signed_in = route.offer(ssh, "otto", agent, keys, password).await.map(|_| ());
    serving.abort();
    let asked = asked.lock().unwrap().clone();
    (signed_in, asked)
}

fn hint(signed_in: Result<(), Failure>) -> String {
    let failure = signed_in.unwrap_err();
    assert_eq!(failure.message, "The SSH server at 127.0.0.1 refused this sign-in");
    failure.hint.unwrap()
}

/// However many keys there are, and however few refusals the server stands.
#[tokio::test(flavor = "multi_thread")]
async fn the_password_always_gets_its_turn() {
    for hangs_up in [HangsUp::Instead, HangsUp::After] {
        for stands in [1, 2, 3, 4, 5, 6, 10] {
            for n in [0, 1, 3, 4, 5, 6, 7, 30] {
                let rules = Rules { stands, hangs_up, ..OPENSSH };
                let (signed_in, asked) = sign_in(&rules, None, files(0..n), Some(PASSWORD)).await;
                let what = format!("{n} keys, {stands} refusals: {asked:?}");
                assert!(signed_in.is_ok(), "{what}");
                assert!(asked.len() <= 2, "{what}");
                // The server never has to hang up, as OpenSSH comes.
                assert!(asked.len() == 1 || stands < 6, "{what}");
                assert_eq!(asked.last().unwrap().last().unwrap(), "password", "{what}");
            }
        }
    }
}

/// With a wrong password, or none, as many keys are tried as two connections take: more than
/// the six there used to be.
#[tokio::test(flavor = "multi_thread")]
async fn a_key_further_down_is_found() {
    for (password, within) in [(None, 11), (Some("wrong"), 10)] {
        for right in 0..13 {
            let rules = Rules { key: Some(right), ..OPENSSH };
            let (signed_in, asked) = sign_in(&rules, None, files(0..13), password).await;
            assert_eq!(signed_in.is_ok(), right < within, "key {right}, {password:?}: {asked:?}");
            assert!(asked.len() <= 2, "{asked:?}");
        }
    }
}

/// Some servers stand any number: OpenSSH 10.6 doesn't count the keys it's only asked about,
/// and others are set to. There, every key is tried.
#[tokio::test(flavor = "multi_thread")]
async fn a_patient_server_is_asked_about_every_key() {
    for password in [None, Some("wrong")] {
        let rules = Rules { key: Some(29), stands: 100, ..OPENSSH };
        let (signed_in, asked) = sign_in(&rules, None, files(0..30), password).await;
        assert!(signed_in.is_ok(), "{password:?}: {asked:?}");
        assert_eq!(asked.len(), 1);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn what_s_tried_and_what_it_says_of_it() {
    // Few enough for one connection: the keys, then the password.
    let (refused, asked) = sign_in(&OPENSSH, None, files(0..3), Some("wrong")).await;
    assert_eq!(asked, [["0", "1", "2", "password"]]);
    let everything = "Tried your SSH agent, the keys in ~/.ssh and the password. \
                      Check the SSH user, or name an identity file.";
    assert_eq!(hint(refused), everything);
    let (refused, asked) = sign_in(&OPENSSH, None, files([]), None).await;
    assert_eq!(asked, [[""; 0]]);
    assert_eq!(
        hint(refused),
        "Tried your SSH agent and the keys in ~/.ssh. Check the SSH user, or name an identity file."
    );

    // More: the password before the server's patience is out, and the rest over another.
    let (refused, asked) = sign_in(&OPENSSH, None, files(0..12), Some("wrong")).await;
    let (first, second) = (["0", "1", "2", "3", "password", "4"], ["4", "5", "6", "7", "8", "9"]);
    assert_eq!(asked, [first, second]);
    assert_eq!(
        hint(refused),
        "Tried the password and 9 of your 12 SSH keys, as servers hang up after a few. \
         Check the SSH user, or name the identity file to use."
    );
    let (refused, _) = sign_in(&OPENSSH, None, files(0..12), None).await;
    assert!(hint(refused).starts_with("Tried 10 of your 12 SSH keys, as servers"));

    // It hung up sooner than that: the password first, next time, and then the key it may not
    // have looked at.
    for (hangs_up, last) in [(HangsUp::Instead, "2"), (HangsUp::After, "1")] {
        let rules = Rules { stands: 3, hangs_up, ..OPENSSH };
        let (_, asked) = sign_in(&rules, None, files(0..12), Some("wrong")).await;
        assert_eq!(asked[1][0], "password", "{asked:?}");
        assert!(asked[0].contains(&last.to_owned()), "{asked:?}");
    }

    // And took no other: it doesn't say the password was tried.
    let rules = Rules { stands: 3, connections: 1, ..OPENSSH };
    let (refused, asked) = sign_in(&rules, None, files(0..12), Some(PASSWORD)).await;
    assert_eq!(asked, [["0", "1", "2"]]);
    assert!(hint(refused).starts_with("The server hung up on your SSH keys before the password was tried"));
}

/// The same key twice, in the agent or in ~/.ssh too, is one refusal and not two.
#[tokio::test(flavor = "multi_thread")]
async fn a_key_refused_isn_t_offered_again() {
    let agent = agent_with(&[1, 2], &[]).await;
    let mut keys: VecDeque<Key> =
        [1, 2, 1].map(|n| Key::Agent(key(n).public_key().clone())).into_iter().collect();
    keys.extend(files([2, 3]));
    let (refused, asked) = sign_in(&OPENSSH, Some(agent), keys, None).await;
    assert_eq!(asked, [["1", "2", "3"]]);
    assert!(refused.is_err());
}

/// An agent that won't sign, being locked or told not to, leaves the same key in ~/.ssh to use.
#[tokio::test(flavor = "multi_thread")]
async fn a_key_the_agent_won_t_sign_with_is_tried_from_its_file() {
    let rules = Rules { key: Some(1), ..OPENSSH };
    let agents = || VecDeque::from([Key::Agent(key(1).public_key().clone())]);
    let (signed_in, _) = sign_in(&rules, Some(agent_with(&[1], &[]).await), agents(), None).await;
    signed_in.unwrap();
    let (refused, _) = sign_in(&rules, Some(agent_with(&[], &[1]).await), agents(), None).await;
    refused.unwrap_err();
    let mut keys = agents();
    keys.extend(files([1]));
    let (signed_in, asked) = sign_in(&rules, Some(agent_with(&[], &[1]).await), keys, None).await;
    signed_in.unwrap();
    assert_eq!(asked, [["1", "1"]]);
}

/// A server that wants a key and then the password, wherever among the keys the right one is.
#[tokio::test(flavor = "multi_thread")]
async fn a_key_and_then_the_password() {
    for right in 0..8 {
        let rules = Rules { key: Some(right), both: true, ..OPENSSH };
        let (signed_in, asked) = sign_in(&rules, None, files(0..8), Some(PASSWORD)).await;
        assert!(signed_in.is_ok(), "key {right}: {asked:?}");
        let last = asked.last().unwrap();
        assert_eq!(last[last.len() - 2..], [right.to_string(), "password".to_owned()]);
        let (refused, _) = sign_in(&rules, None, files(0..8), Some("wrong")).await;
        assert!(refused.is_err());
    }
}

/// Something else that answers the second connection gets no password and no key.
#[tokio::test(flavor = "multi_thread")]
async fn the_second_connection_checks_the_server_too() {
    let rules = Rules { stands: 3, replaced: true, ..OPENSSH };
    let (refused, asked) = sign_in(&rules, None, files(0..12), Some(PASSWORD)).await;
    let failure = refused.unwrap_err();
    assert_eq!(failure.message, "This SSH server's key has changed");
    assert!(failure.host_key.unwrap().changed);
    assert_eq!(asked[1..], [[""; 0]]);
}
