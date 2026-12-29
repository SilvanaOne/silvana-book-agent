//! `find-party` against an rpc in this process that answers its two calls.

use std::convert::Infallible;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use orderbook_proto::ledger::GetServiceInfoResponse;
use orderbook_proto::orderbook::{GetPartyByRootKeysResponse, PartyByRootKeys};
use signing_gate::found::sample;
use tonic::codegen::{BoxFuture, http};
use tonic::{Response, Status};

use super::*;
use crate::control::test_support::Prost;

const DEVNET: &str = "global-domain::1220be58";

/// What the rpc answers, and what it was asked.
struct Held {
    synchronizer: String,
    parties: Result<Vec<PartyByRootKeys>, Status>,
    asked: Mutex<Vec<GetPartyByRootKeysRequest>>,
}

#[derive(Clone)]
struct Fake<const LEDGER: bool>(Arc<Held>);

impl<const LEDGER: bool> tonic::server::NamedService for Fake<LEDGER> {
    const NAME: &'static str =
        if LEDGER { "silvana.ledger.v1.DAppProviderService" } else { "silvana.orderbook.v1.AgentSessionService" };
}

struct Info(Arc<Held>);

impl tonic::server::UnaryService<GetServiceInfoRequest> for Info {
    type Response = GetServiceInfoResponse;
    type Future = BoxFuture<Response<Self::Response>, Status>;
    fn call(&mut self, _: tonic::Request<GetServiceInfoRequest>) -> Self::Future {
        let synchronizer_id = self.0.synchronizer.clone();
        Box::pin(async move { Ok(Response::new(GetServiceInfoResponse { synchronizer_id, ..Default::default() })) })
    }
}

struct Lookup(Arc<Held>);

impl tonic::server::UnaryService<GetPartyByRootKeysRequest> for Lookup {
    type Response = GetPartyByRootKeysResponse;
    type Future = BoxFuture<Response<Self::Response>, Status>;
    fn call(&mut self, request: tonic::Request<GetPartyByRootKeysRequest>) -> Self::Future {
        assert!(request.metadata().get("authorization").is_none(), "no login");
        self.0.asked.lock().unwrap().push(request.into_inner());
        let parties = self.0.parties.clone();
        Box::pin(async move { Ok(Response::new(GetPartyByRootKeysResponse { parties: parties? })) })
    }
}

impl<B, const LEDGER: bool> tonic::codegen::Service<http::Request<B>> for Fake<LEDGER>
where
    B: tonic::codegen::Body + Send + 'static,
    B::Error: Into<tonic::codegen::StdError> + Send + 'static,
{
    type Response = http::Response<tonic::body::Body>;
    type Error = Infallible;
    type Future = BoxFuture<Self::Response, Infallible>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: http::Request<B>) -> Self::Future {
        let held = self.0.clone();
        Box::pin(async move {
            Ok(match request.uri().path().rsplit('/').next() {
                Some("GetServiceInfo") => {
                    let codec = Prost::<GetServiceInfoResponse, GetServiceInfoRequest>::default();
                    tonic::server::Grpc::new(codec).unary(Info(held), request).await
                }
                Some("GetPartyByRootKeys") => {
                    let codec = Prost::<GetPartyByRootKeysResponse, GetPartyByRootKeysRequest>::default();
                    tonic::server::Grpc::new(codec).unary(Lookup(held), request).await
                }
                _ => Status::unimplemented("another call").into_http(),
            })
        })
    }
}

/// One run of the command against an rpc that holds this; the folder goes with it.
struct Run {
    folder: PathBuf,
    held: Arc<Held>,
    found: Result<bool>,
    said: String,
}

impl Run {
    async fn of(name: &str, by: By, synchronizer: &str, parties: Result<Vec<PartyByRootKeys>, Status>) -> Self {
        let folder = std::env::temp_dir().join(format!("find-party-{name}-{}", std::process::id()));
        std::fs::create_dir(&folder).unwrap();
        let held = Arc::new(Held { synchronizer: synchronizer.into(), parties, asked: Mutex::default() });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let rpc = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(
            tonic::transport::Server::builder()
                .add_service(Fake::<true>(held.clone()))
                .add_service(Fake::<false>(held.clone()))
                .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener)),
        );
        let mut said = Vec::new();
        let found = find(&rpc, "devnet", &by, &folder.join("party.json"), &mut said).await;
        server.abort();
        Self { folder, held, found, said: String::from_utf8(said).unwrap() }
    }

    fn file(&self) -> Option<Vec<u8>> {
        std::fs::read(self.folder.join("party.json")).ok()
    }

    fn refused(&self) -> String {
        assert!(self.file().is_none(), "nothing is written");
        format!("{:#}", self.found.as_ref().unwrap_err())
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.folder);
    }
}

fn roots(party: &FoundParty) -> By {
    By::Roots(Box::new(party.root_keys.public_keys().unwrap()))
}

fn start(party: &FoundParty) -> By {
    By::new(None, Some(&party.party_id[.."lp-1::".len() + 12])).unwrap()
}

#[tokio::test]
async fn a_party_is_found_by_its_roots_or_the_start_of_its_id_and_written() {
    let party = sample::found("lp-1").unwrap();
    let rotated = sample::found_after_root_rotation("lp-1").unwrap();
    for (name, by, party) in
        [("roots", roots(&party), &party), ("start", start(&party), &party), ("rotated", roots(&rotated), &rotated)]
    {
        let asked = by.request();
        let run = Run::of(name, by, DEVNET, Ok(vec![sample::answer(party).unwrap()])).await;
        assert!(*run.found.as_ref().unwrap(), "{name}");
        assert_eq!(FoundParty::from_json(&run.file().unwrap()).unwrap(), *party);
        assert_eq!(*run.held.asked.lock().unwrap(), [asked]);
        assert!(run.said.contains(&party.party_id), "{}", run.said);
    }
}

#[tokio::test]
async fn no_party_is_an_answer_and_not_an_error() {
    let party = sample::found("lp-1").unwrap();
    for (name, by) in [("none-roots", roots(&party)), ("none-start", start(&party))] {
        let run = Run::of(name, by, DEVNET, Ok(Vec::new())).await;
        assert!(!run.found.as_ref().unwrap(), "{name}");
        assert!(run.file().is_none() && run.said.starts_with("No party on devnet"), "{}", run.said);
    }
}

#[tokio::test]
async fn several_parties_are_listed_and_none_is_written() {
    let (one, two) = (sample::found("lp-1").unwrap(), sample::found("lp-2").unwrap());
    let answer = vec![sample::answer(&one).unwrap(), sample::answer(&two).unwrap()];
    let run = Run::of("several", roots(&one), DEVNET, Ok(answer)).await;
    assert!(run.refused().contains("2 parties fit: name one with --party-start"));
    assert!(run.said.contains(&one.party_id) && run.said.contains(&two.party_id), "{}", run.said);
}

#[tokio::test]
async fn an_answer_that_does_not_fit_is_refused() {
    let party = sample::found("lp-1").unwrap();
    let rotated = sample::found_after_root_rotation("lp-1").unwrap();
    let answer = |party: &FoundParty| Ok(vec![sample::answer(party).unwrap()]);

    let run = Run::of("other-roots", roots(&party), DEVNET, answer(&rotated)).await;
    assert!(run.refused().contains("has other roots than were asked for"));
    let run = Run::of("other-start", start(&party), DEVNET, answer(&sample::found("lp-2").unwrap())).await;
    assert!(run.refused().contains("does not start with lp-1::1220"));
    let unlinked = FoundParty { root_links: Vec::new(), ..rotated.clone() };
    let run = Run::of("no-links", roots(&rotated), DEVNET, answer(&unlinked)).await;
    assert!(run.refused().contains("takes 1 root links, not 0"));
    let run = Run::of("limited", roots(&party), DEVNET, Err(Status::resource_exhausted("too many requests"))).await;
    assert!(run.refused().contains("GetPartyByRootKeys RPC failed"));

    let mainnet = Synchronizer::pinned("mainnet").unwrap();
    let run = Run::of("elsewhere", roots(&party), mainnet, answer(&party)).await;
    assert!(run.refused().contains("is not devnet's"));
    assert!(run.held.asked.lock().unwrap().is_empty(), "nothing was asked for");
}

#[test]
fn the_synchronizer_is_the_networks_own() {
    let mainnet = Synchronizer::pinned("mainnet").unwrap();
    check_synchronizer("mainnet", mainnet).unwrap();
    check_synchronizer("mainnet", &format!("{mainnet}::36-7")).unwrap();
    check_synchronizer("devnet", DEVNET).unwrap();
    for (network, named) in [("mainnet", DEVNET), ("mainnet", ""), ("devnet", ""), ("devnet", mainnet)] {
        assert!(check_synchronizer(network, named).is_err(), "{network} {named}");
    }
}

#[test]
fn the_public_root_file_names_the_roots() {
    let folder = std::env::temp_dir().join(format!("find-party-file-{}", std::process::id()));
    std::fs::create_dir(&folder).unwrap();
    let file = folder.join("root-pub.json");
    let party = sample::found("lp-1").unwrap();
    let keys = party.root_keys.public_keys().unwrap();
    let public = RootPub {
        p384_spki: party.root_keys.p384_spki.clone(),
        mldsa65_spki: party.root_keys.mldsa65_spki.clone(),
        p384_fingerprint: keys[0].canton_fingerprint(),
        mldsa65_fingerprint: keys[1].canton_fingerprint(),
        namespace: party.party_id["lp-1::".len()..].to_owned(),
    };
    std::fs::write(&file, serde_json::to_vec(&public).unwrap()).unwrap();
    let taken = By::new(Some(&file), None);
    std::fs::write(&file, b"{}").unwrap();
    let refused = By::new(Some(&file), None);
    std::fs::remove_dir_all(&folder).unwrap();
    assert!(matches!(taken.unwrap(), By::Roots(roots) if *roots == keys));
    assert!(refused.err().unwrap().to_string().contains("is not a public root file"));
    assert!(By::new(None, None).is_err() && By::new(None, Some("lp-1::1220")).is_err());
}
