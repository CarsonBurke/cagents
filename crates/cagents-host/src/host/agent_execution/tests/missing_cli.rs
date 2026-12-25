//! A new agent whose provider's CLI isn't on this computer is refused before
//! there is one.
use super::*;
use crate::{host::client::process_request, terminal_ipc::ProtocolErrorCode};

#[test]
fn an_agent_whose_cli_is_missing_is_refused_before_it_exists() {
    if isolated("host::agent_execution::tests::missing_cli::an_agent_whose_cli_is_missing_is_refused_before_it_exists").is_some()
    {
        return;
    }
    const PERSON: u64 = 1;
    let (host, mut request, _) = fixture();
    host.lock().unwrap().register_client(PERSON);
    let provider = Provider::Omp;
    let Destination::New(spec) = &mut request.destination else {
        unreachable!()
    };
    spec.provider = provider;
    let spawn = || {
        process_request(
            &host,
            PERSON,
            ClientRequest::Agent {
                authority: Authority::default(),
                operation: Operation::Submit(request.clone()),
            },
        )
        .map(|(response, _, _)| match response {
            ServerResponse::Agent(Reply::Accepted(accepted)) => accepted,
            response => panic!("unexpected spawn reply {response:?}"),
        })
    };
    let agents = || {
        let registry = registry(&host).unwrap();
        let registry = registry.lock().unwrap();
        registry.agents(None).unwrap().len()
    };

    let refused = spawn().unwrap_err();
    assert_eq!(refused.code, ProtocolErrorCode::InvalidRequest);
    assert_eq!(
        refused.message,
        crate::account::install::refusal(provider),
        "the refusal says what is missing and how to install it"
    );
    assert_eq!(agents(), 0);

    // Installed while the daemon runs, as the refusal says to.
    let bin = Path::new(&std::env::var_os("HOME").unwrap()).join(".local/bin");
    std::fs::create_dir_all(&bin).unwrap();
    let cli = bin.join(provider.executable());
    std::fs::write(&cli, "#!/bin/sh\nexit 1\n").unwrap();
    std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o700)).unwrap();
    let started = spawn().unwrap();
    assert!(started.created);
    assert_eq!(agents(), 1);
    settled(&host, started.run.id);

    // The same request finds its agent, even once the CLI is gone again.
    std::fs::remove_file(&cli).unwrap();
    let repeated = spawn().unwrap();
    assert!(!repeated.created);
    assert_eq!(repeated.agent.id, started.agent.id);
    assert_eq!(agents(), 1);
}
