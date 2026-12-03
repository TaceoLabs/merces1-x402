use std::{
    str::FromStr as _,
    sync::Arc,
    time::{Duration, Instant},
};

use alloy::{
    eips::BlockNumberOrTag,
    network::EthereumWallet,
    primitives::Address,
    providers::{DynProvider, Provider as _, ProviderBuilder, WsConnect},
    rpc::types::Filter,
    signers::local::PrivateKeySigner,
    sol_types::SolEvent as _,
};
use axum::Router;
use contract_rs::merces::{
    Merces::{self},
    MercesContract,
};
use eyre::ContextCompat as _;
use futures::StreamExt as _;
use mpc_core::protocols::rep3::network::Rep3NetworkExt;
use mpc_net::tcp_session::{NetworkConfig, TcpNetworkHandler};
use mpc_nodes::{
    Action,
    circom::{config::CircomConfig, groth16::Groth16Material},
    map::{DepositValueShare, PrivateDeposit},
};
use secrecy::ExposeSecret as _;
use taceo_nodes_common::{
    StartedServices,
    web3::{HttpRpcProvider, HttpRpcProviderBuilder},
};
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;

use crate::{
    config::Merces1NodeServiceConfig,
    db::{DbPool, TransactionKind},
};

mod api;
pub mod config;
mod db;

/// Shared state injected into axum handlers.
#[derive(Clone)]
#[expect(dead_code)]
pub struct AppState {
    /// Tracks which background services have started.
    started_services: StartedServices,
    /// map
    map: Arc<RwLock<PrivateDeposit<Address, DepositValueShare<ark_bn254::Fr>>>>,
    network: TcpNetworkHandler,
    http_provider: HttpRpcProvider,
    ws_provider: DynProvider,
    chain_id: u64,
    config: Merces1NodeServiceConfig,
    db: DbPool,
}

pub async fn start(
    config: Merces1NodeServiceConfig,
    cancellation_token: CancellationToken,
) -> eyre::Result<(Router, tokio::task::JoinHandle<eyre::Result<()>>)> {
    let started_services = StartedServices::new();

    let signer = PrivateKeySigner::from_str(config.wallet_private_key.expose_secret())?;
    // let wallet_address = signer.address();
    let wallet = EthereumWallet::from(signer);

    let http_provider = HttpRpcProviderBuilder::with_config(&config.rpc_provider_config)
        .environment(config.environment)
        .wallet(wallet.clone())
        .build()?;
    let ws_provider = ProviderBuilder::new()
        .connect_ws(WsConnect::new(&config.ws_rpc_url))
        .await?
        .erased();
    let chain_id = http_provider.get_chain_id().await?;

    let network = TcpNetworkHandler::new(NetworkConfig {
        party_id: config.party_id,
        bind_addr: config.mpc_bind_addr,
        node_addrs: config.node_addrs.clone(),
        tls: None,
        init_session_timeout: Some(config.mpc_net_init_session_timeout),
        timeout: Some(config.mpc_net_timeout),
        flush_timeout: Some(config.mpc_net_timeout),
        time_to_idle: config.mpc_net_init_session_timeout * 2, // remove sessions that are idle for too long, to prevent hanging sessions in case of failures
        max_frame_length: mpc_net::DEFAULT_MAX_FRAME_LENGTH,
    })
    .await?;

    let mpc_sk = ark_babyjubjub::Fr::from_str(config.mpc_sk.expose_secret()).expect("valid mpc_sk");

    let groth16_material = CircomConfig::get_transfer_key_material_from_file(
        &config.zkey_path,
        &config.circuit_path,
        &config.circom_lib_path,
    )?;

    let contract = MercesContract {
        contract_address: config.merces_contract,
    };

    let db = DbPool::open(
        &config.postgres_config.connection_string,
        &config.postgres_config.schema,
        config.postgres_config.acquire_timeout,
    )
    .await?;

    let map = db.load_map().await?;
    let map = Arc::new(RwLock::new(map));
    let mut current_action_index = 0;

    let event_signatures = vec![
        Merces::Deposit::SIGNATURE_HASH,
        Merces::Withdraw::SIGNATURE_HASH,
        Merces::Transfer::SIGNATURE_HASH,
        Merces::TransferFrom::SIGNATURE_HASH,
    ];

    let filter = Filter::new()
        .address(config.merces_contract)
        .event_signature(event_signatures)
        .from_block(BlockNumberOrTag::Latest);

    // subscribe to events before processing the queue to avoid missing events that are emitted while processing the queue
    let mut stream = ws_provider.subscribe_logs(&filter).await?.into_stream();

    let num_items = contract.get_queue_size(&http_provider).await?;
    tracing::debug!("Action queue size on startup: {num_items}");

    // TODO if more than `NUM_TRANSACTIONS` are in queue here, we will miss them here and pick them up only when a new events is emitted.
    // This is not ideal but it should work out eventually, every new event will just process more actions until we catch up.
    process_queue(
        &contract,
        &http_provider,
        &network,
        config.party_id,
        mpc_sk,
        &groth16_material,
        &db,
        &map,
        config.mpc_net_init_session_timeout,
        &mut current_action_index,
    )
    .await?;

    let started = started_services.new_service();
    started.store(true, std::sync::atomic::Ordering::Relaxed);

    let task = tokio::spawn({
        let map = Arc::clone(&map);
        let network = network.clone();
        let http_provider = http_provider.clone();
        let db = db.clone();
        async move {
            let _drop_guard = cancellation_token.drop_guard_ref();

            loop {
                let log = tokio::select! {
                    log = stream.next() => {
                        log.ok_or_else(|| eyre::eyre!("logs subscribe stream was closed"))?
                    }
                    _ = cancellation_token.cancelled() => {
                        tracing::info!("Cancellation received, stopping event handler");
                        break;
                    }
                };

                tracing::debug!("Received action log: {:?}", log);

                let action_index = contract_rs::u256_to_usize(
                    (*log
                        .topics()
                        .get(1)
                        .context("topic1 (action_index) not found in log")?)
                    .into(),
                )?;

                if action_index <= current_action_index {
                    tracing::debug!("Already processed action index {action_index}, skipping");
                    continue;
                }

                process_queue(
                    &contract,
                    &http_provider,
                    &network,
                    config.party_id,
                    mpc_sk,
                    &groth16_material,
                    &db,
                    &map,
                    config.mpc_net_init_session_timeout,
                    &mut current_action_index,
                )
                .await?;
            }
            Ok(())
        }
    });

    let app_state = AppState {
        started_services,
        map,
        network,
        http_provider,
        ws_provider,
        chain_id,
        config,
        db,
    };

    let router = api::routes(app_state);

    Ok((router, task))
}

#[expect(clippy::too_many_arguments)]
async fn process_queue(
    contract: &MercesContract,
    provider: &DynProvider,
    network: &TcpNetworkHandler,
    party_id: usize,
    my_key: ark_babyjubjub::Fr,
    proving_key: &Groth16Material,
    db: &DbPool,
    map: &RwLock<PrivateDeposit<Address, DepositValueShare<ark_bn254::Fr>>>,
    mpc_net_init_session_timeout: Duration,
    current_action_index: &mut usize,
) -> eyre::Result<()> {
    tracing::info!("Processing action queue");
    let start = Instant::now();
    // TODO need to do this concurrently
    tracing::debug!("Initializing MPC network sessions");
    let mpc_net_init_start = Instant::now();
    let nets = tokio::time::timeout(mpc_net_init_session_timeout, async {
        let mut nets = Vec::with_capacity(CircomConfig::NUM_TRANSACTIONS);
        for i in 0..CircomConfig::NUM_TRANSACTIONS {
            let net = network.init_session(i as u128).await?;
            nets.push(net);
        }
        eyre::Ok(nets)
    })
    .await??;
    tracing::debug!(
        "MPC network sessions initialized after {:?}",
        mpc_net_init_start.elapsed()
    );

    let (action_indices, actions, ciphertexts) = contract
        .read_queue(CircomConfig::NUM_TRANSACTIONS, provider)
        .await?;
    let queue_size = actions.len();

    tracing::debug!("Read {queue_size} actions from contract, sync with other nodes",);
    let (queue_size_prev, queue_size_next) =
        tokio::task::block_in_place(|| nets[0].broadcast(queue_size))?;
    let queue_size = queue_size.min(queue_size_prev).min(queue_size_next);
    tracing::debug!("Synchronized queue size: {queue_size}");

    if queue_size == 0 {
        tracing::debug!("Nothing to do");
        return Ok(());
    }

    let actions = &actions[..queue_size];
    let action_indices = &action_indices[..queue_size];
    let ciphertexts = &ciphertexts[..queue_size];

    let first = action_indices.first().expect("at least one action");
    let last = action_indices.last().expect("at least one action");
    let action_indices = *first..=*last;

    tracing::info!("Processing {} actions {action_indices:?}", actions.len(),);

    let mut map = map.write().await;
    let (applied_transactions, commitments, valid, proof, public_inputs, updated, actions) =
        tokio::task::block_in_place(|| {
            mpc_nodes::mpc_party(
                &my_key,
                actions,
                ciphertexts,
                proving_key,
                &mut map,
                nets.as_slice().try_into().unwrap(),
            )
        })?;

    tracing::info!("Finished MPC computation, verifying proof");

    if !proving_key.verify(&proof, &public_inputs)? {
        eyre::bail!("Proof verification failed");
    }

    // drop write guard to release lock now that the proof is verified the balance shares can be read again
    drop(map);

    tracing::info!(
        "Proof verified successfully, applied {}/{} actions",
        applied_transactions,
        actions.len()
    );

    tracing::info!("Updating DB");
    db.update_map(&updated).await?;

    // only one party needs to submit the result to the contract
    let receipt = if party_id == 0 {
        tracing::info!("Submitting MPC result to contract");

        let commitments = commitments
            .into_iter()
            .map(contract_rs::bn254_fr_to_u256)
            .collect::<Vec<_>>();
        let beta = public_inputs[0];

        let (_, receipt) = contract
            .process_mpc(
                provider,
                applied_transactions,
                commitments.try_into().unwrap(),
                valid.clone().try_into().unwrap(),
                beta,
                proof,
            )
            .await?;
        Some(receipt)
    } else {
        None
    };

    tracing::debug!("Sync with other nodes after on-chain update");
    let sentinel = 42u64; // arbitrary value to broadcast to check if other nodes have processed the on-chain update
    let (prev_sentinel, next_sentinel) = tokio::time::timeout(
        Duration::from_secs(30),
        tokio::task::spawn_blocking(move || nets[0].broadcast(sentinel)),
    )
    .await???;
    eyre::ensure!(
        prev_sentinel == sentinel && next_sentinel == sentinel,
        "Failed to sync with other nodes after on-chain update"
    );

    // TODO if this fails for some nodes we are stuck in a bad state
    tracing::debug!("Committing map update to DB");
    let mut tx = db.pool.begin().await?;
    db.commit_map_update(
        &updated
            .iter()
            .map(|(address, _)| *address)
            .collect::<Vec<_>>(),
        &mut tx,
    )
    .await?;
    let tx_hash = receipt.map(|receipt| receipt.transaction_hash);
    for (action, valid) in actions.into_iter().zip(valid) {
        if !valid {
            continue;
        }
        match action {
            Action::Deposit(receiver, amount) => {
                db.insert_transaction(
                    Address::default(),
                    receiver,
                    TransactionKind::Deposit,
                    tx_hash,
                    Some(amount),
                    None,
                    None,
                    &mut tx,
                )
                .await?
            }
            Action::Withdraw(sender, amount) => {
                db.insert_transaction(
                    sender,
                    Address::default(),
                    TransactionKind::Withdraw,
                    tx_hash,
                    Some(amount),
                    None,
                    None,
                    &mut tx,
                )
                .await?
            }
            Action::Transfer(sender, receiver, amount_share, _, amount_commitment) => {
                db.insert_transaction(
                    sender,
                    receiver,
                    TransactionKind::Transfer,
                    tx_hash,
                    None,
                    Some(amount_commitment),
                    Some(amount_share),
                    &mut tx,
                )
                .await?
            }
        }
    }
    tx.commit().await?;

    tracing::info!(
        "Finished processing actions {action_indices:?} after {:?}",
        start.elapsed()
    );

    *current_action_index = *last;

    Ok(())
}
