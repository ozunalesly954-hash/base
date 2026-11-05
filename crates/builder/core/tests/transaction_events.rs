//! Integration tests for AT builder audit-event emission.

#![allow(missing_docs)]

use std::time::Duration;

use alloy_eips::eip2718::Encodable2718;
use alloy_network::TransactionResponse;
use alloy_primitives::{Address, U256};
use alloy_provider::Provider;
use base_builder_core::{
    BuilderApiExtension, BuilderApiExtensionConfig, BuilderConfig, DEFAULT_MAX_VALIDITY_PREDICATES,
    test_utils::{
        ChainDriverExt, LocalInstanceBuilder, ONE_ETH, TransactionBuilderExt,
        chain_spec_with_upgrade, default_node_config, get_available_port,
        node_config_with_chain_spec,
    },
};
use base_common_evm::BaseUpgrade;
use base_execution_chainspec::BaseChainSpec;
use base_execution_txpool::{
    TransactionValidity, ValidatedTransaction, ValidityOperator, ValidityPredicate,
};
use base_observability_events::{TransactionEventCapture, TransactionEventType};
use reth_node_builder::NodeConfig;

fn validity_instance() -> LocalInstanceBuilder {
    LocalInstanceBuilder::new(BuilderConfig::for_tests()).install_ext::<BuilderApiExtension>(
        BuilderApiExtensionConfig::new(DEFAULT_MAX_VALIDITY_PREDICATES).with_noop_metering(),
    )
}

#[tokio::test]
async fn recoverable_predicate_emits_builder_deferred() -> eyre::Result<()> {
    let capture = TransactionEventCapture::install();
    let instance = validity_instance().build().await?;
    let driver = instance.driver().await?;
    let accounts = driver.fund_accounts(2, ONE_ETH).await?;
    let watched = Address::random();

    let gated = driver
        .create_transaction()
        .with_signer(&accounts[0])
        .with_to(Address::random())
        .with_max_priority_fee_per_gas(100)
        .build()
        .await;
    let gated_hash = gated.tx_hash();
    driver
        .provider()
        .raw_request::<_, ()>(
            "base_insertValidatedTransaction".into(),
            (ValidatedTransaction {
                sender: accounts[0].address(),
                raw: gated.encoded_2718().into(),
                metering: None,
                extensions: TransactionValidity {
                    validity: vec![ValidityPredicate::Balance {
                        address: watched,
                        op: ValidityOperator::Equal,
                        value: U256::from_limbs([1, 0, 0, 0]),
                    }],
                    validity_signature: None,
                },
            },),
        )
        .await?;

    let trigger_hash = *driver
        .create_transaction()
        .with_signer(&accounts[1])
        .with_to(watched)
        .with_value(1)
        .with_max_priority_fee_per_gas(50)
        .send()
        .await?
        .tx_hash();

    let block = driver.build_new_block().await?;
    let included: Vec<_> = block
        .transactions
        .into_transactions()
        .filter_map(|transaction| {
            [gated_hash, trigger_hash]
                .contains(&transaction.tx_hash())
                .then(|| transaction.tx_hash())
        })
        .collect();
    assert_eq!(included, [trigger_hash, gated_hash]);

    let gated_types: Vec<_> = capture
        .events()
        .into_iter()
        .filter(|event| event.tx_hash == Some(gated_hash))
        .map(|event| event.event_type)
        .collect();
    assert!(
        gated_types.contains(&TransactionEventType::BuilderDeferred),
        "recoverable predicate must emit BUILDER_DEFERRED, got {gated_types:?}"
    );
    assert!(
        !gated_types.contains(&TransactionEventType::BuilderRejected),
        "parked transactions must not be labeled BUILDER_REJECTED, got {gated_types:?}"
    );
    assert!(
        !gated_types.contains(&TransactionEventType::BuilderExpired),
        "recoverable predicates must not emit BUILDER_EXPIRED, got {gated_types:?}"
    );
    assert!(
        capture
            .events()
            .iter()
            .filter(|event| event.tx_hash == Some(gated_hash))
            .all(|event| !event.data.contains_key("validity_predicates")),
        "downstream builder events must not repeat validity_predicates"
    );

    Ok(())
}

/// A transaction that stays blocked is re-evaluated and parked again on every flashblock of every
/// block, but the journal records its deferral once.
#[tokio::test]
async fn blocked_transaction_emits_one_builder_deferred_across_blocks() -> eyre::Result<()> {
    let capture = TransactionEventCapture::install();
    let instance = validity_instance().build().await?;
    let driver = instance.driver().await?;
    let accounts = driver.fund_accounts(1, ONE_ETH).await?;

    let blocked = driver
        .create_transaction()
        .with_signer(&accounts[0])
        .with_to(Address::random())
        .build()
        .await;
    let blocked_hash = blocked.tx_hash();
    driver
        .provider()
        .raw_request::<_, ()>(
            "base_insertValidatedTransaction".into(),
            (ValidatedTransaction {
                sender: accounts[0].address(),
                raw: blocked.encoded_2718().into(),
                metering: None,
                extensions: TransactionValidity {
                    validity: vec![ValidityPredicate::Balance {
                        address: Address::random(),
                        op: ValidityOperator::Equal,
                        value: U256::from(1),
                    }],
                    validity_signature: None,
                },
            },),
        )
        .await?;

    for _ in 0..2 {
        let block = driver.build_new_block().await?;
        assert!(
            !block.transactions.into_transactions().any(|tx| tx.tx_hash() == blocked_hash),
            "a transaction whose predicate never holds must not be included"
        );
    }

    let events = capture.events();
    let deferred_in_flashblocks: Vec<_> = events
        .iter()
        .filter(|event| {
            event.tx_hash == Some(blocked_hash)
                && event.event_type == TransactionEventType::BuilderDeferred
        })
        .map(|event| event.data["flashblock_index"].clone())
        .collect();
    assert_eq!(deferred_in_flashblocks.len(), 1, "deferred in {deferred_in_flashblocks:?}");
    assert!(
        !events.iter().any(|event| event.event_type == TransactionEventType::BuilderConsidered),
        "the flashblocks builder must not emit BUILDER_CONSIDERED"
    );

    Ok(())
}

#[tokio::test]
async fn expired_position_predicate_emits_builder_expired() -> eyre::Result<()> {
    let capture = TransactionEventCapture::install();
    let instance = validity_instance().build().await?;
    let driver = instance.driver().await?;
    let accounts = driver.fund_accounts(1, ONE_ETH).await?;

    // Pooled transactions never run at flashblock index 0, so a flashblock-index
    // bound below that is rejected at ingress. A block-number upper bound on the
    // already-mined head is admitted, then terminal on the next payload build.
    let latest = driver.latest().await?;
    let expired = driver
        .create_transaction()
        .with_signer(&accounts[0])
        .with_to(Address::random())
        .build()
        .await;
    let expired_hash = expired.tx_hash();
    driver
        .provider()
        .raw_request::<_, ()>(
            "base_insertValidatedTransaction".into(),
            (ValidatedTransaction {
                sender: accounts[0].address(),
                raw: expired.encoded_2718().into(),
                metering: None,
                extensions: TransactionValidity {
                    validity: vec![ValidityPredicate::BlockNumber {
                        op: ValidityOperator::LessThanOrEqual,
                        value: U256::from(latest.header.number),
                    }],
                    validity_signature: None,
                },
            },),
        )
        .await?;

    let block = driver.build_new_block().await?;
    assert!(
        !block
            .transactions
            .into_transactions()
            .any(|transaction| transaction.tx_hash() == expired_hash),
        "expired position predicates must never be included"
    );

    let expired_types: Vec<_> = capture
        .events()
        .into_iter()
        .filter(|event| event.tx_hash == Some(expired_hash))
        .map(|event| event.event_type)
        .collect();
    assert!(
        expired_types.contains(&TransactionEventType::BuilderExpired),
        "terminal position predicates must emit BUILDER_EXPIRED, got {expired_types:?}"
    );
    assert!(
        !expired_types.contains(&TransactionEventType::BuilderDeferred),
        "expired transactions must not be parked, got {expired_types:?}"
    );
    assert!(
        !expired_types.contains(&TransactionEventType::BuilderRejected),
        "expired transactions must not be labeled BUILDER_REJECTED, got {expired_types:?}"
    );

    Ok(())
}

#[tokio::test]
async fn expired_flashblock_predicate_releases_same_nonce_before_block_seals() -> eyre::Result<()> {
    const FIRST_FLASHBLOCK_TIMEOUT: Duration = Duration::from_secs(1);
    // The configured block takes two seconds; allow one extra second for sealing and RPC.
    const BLOCK_BUILD_TIMEOUT: Duration = Duration::from_secs(3);

    let mut config = BuilderConfig::for_tests().with_block_time_ms(2000);
    config.flashblocks_ws_addr.set_port(get_available_port());
    let instance = LocalInstanceBuilder::new(config)
        .install_ext::<BuilderApiExtension>(
            BuilderApiExtensionConfig::new(DEFAULT_MAX_VALIDITY_PREDICATES).with_noop_metering(),
        )
        .build()
        .await?;
    let driver = instance.driver().await?;
    let accounts = driver.fund_accounts(1, ONE_ETH).await?;
    let target_block = driver.latest().await?.header.number + 1;
    let listener = instance.spawn_flashblocks_listener();
    // Wait for the WebSocket handshake before asking the driver to build flashblock 1.
    tokio::time::sleep(Duration::from_millis(50)).await;
    let nonce = driver.provider().get_transaction_count(accounts[0].address()).pending().await?;
    let original = driver
        .create_transaction()
        .with_signer(&accounts[0])
        .with_nonce(nonce)
        .with_to(Address::random())
        .with_max_priority_fee_per_gas(100)
        .build()
        .await;
    let original_hash = original.tx_hash();
    driver
        .provider()
        .raw_request::<_, ()>(
            "base_insertValidatedTransaction".into(),
            (ValidatedTransaction {
                sender: accounts[0].address(),
                raw: original.encoded_2718().into(),
                metering: None,
                extensions: TransactionValidity {
                    validity: vec![
                        ValidityPredicate::BlockNumber {
                            op: ValidityOperator::LessThanOrEqual,
                            value: U256::from(target_block),
                        },
                        ValidityPredicate::FlashblockIndex {
                            op: ValidityOperator::LessThanOrEqual,
                            value: U256::from(1),
                        },
                        ValidityPredicate::Balance {
                            address: Address::random(),
                            op: ValidityOperator::GreaterThan,
                            value: U256::ZERO,
                        },
                    ],
                    validity_signature: None,
                },
            },),
        )
        .await?;

    let build = driver.build_new_block();
    tokio::pin!(build);
    tokio::time::timeout(FIRST_FLASHBLOCK_TIMEOUT, async {
        loop {
            if listener.find_flashblock(1).is_some() {
                break Ok::<(), eyre::Report>(());
            }
            tokio::select! {
                result = &mut build => eyre::bail!("block completed before flashblock 1: {:?}", result.as_ref().map(|block| block.header.number)),
                _ = tokio::time::sleep(Duration::from_millis(10)) => {}
            }
        }
    }).await??;

    // The original is parked (not scanned again) but its nonce must be free at publication.
    let replacement = driver
        .create_transaction()
        .with_signer(&accounts[0])
        .with_nonce(nonce)
        .with_to(Address::random())
        .with_max_priority_fee_per_gas(1)
        .send()
        .await?;
    let replacement_hash = *replacement.tx_hash();
    let block = tokio::time::timeout(BLOCK_BUILD_TIMEOUT, build).await??;
    assert!(
        block.transactions.into_transactions().any(|tx| tx.tx_hash() == replacement_hash),
        "unbumped same-nonce transaction should be included in the current block"
    );
    assert!(!listener.contains_transaction(&original_hash));
    listener.stop().await
}

/// Metered gas of a plain value transfer.
const TRANSFER_GAS: u64 = 21_000;
/// A transfer declaring far more gas than it meters.
const OVER_PROVISIONED_TRANSFER_GAS_LIMIT: u64 = 100_000;

/// The `gas_used` and `metered_gas_used` of the `BUILDER_ACCEPTED` event for an
/// over-provisioned transfer included by a builder running `node_config`, and whether the
/// event carried `payer_auth_gas`.
async fn accepted_transfer_gas(
    node_config: NodeConfig<BaseChainSpec>,
) -> eyre::Result<(u64, u64, bool)> {
    let capture = TransactionEventCapture::install();
    let instance = LocalInstanceBuilder::new(BuilderConfig::for_tests())
        .with_node_config(node_config)
        .build()
        .await?;
    let driver = instance.driver().await?;

    let tx = driver
        .create_transaction()
        .random_valid_transfer()
        .with_gas_limit(OVER_PROVISIONED_TRANSFER_GAS_LIMIT)
        .send()
        .await?;
    let tx_hash = *tx.tx_hash();
    let block = driver.build_new_block_with_current_timestamp(None).await?;
    assert!(block.transactions.hashes().any(|hash| hash == tx_hash), "transfer must be included");

    let events = capture.events();
    let accepted = events
        .iter()
        .find(|event| {
            event.tx_hash == Some(tx_hash)
                && event.event_type == TransactionEventType::BuilderAccepted
        })
        .expect("an included transaction emits BUILDER_ACCEPTED");
    let gas_field =
        |name: &str| accepted.data[name].as_u64().unwrap_or_else(|| panic!("{name} must be a u64"));
    Ok((
        gas_field("gas_used"),
        gas_field("metered_gas_used"),
        accepted.data.contains_key("payer_auth_gas"),
    ))
}

/// Before gas-limit billing the accepted event's billed and metered gas are the same metered
/// figure, giving the data team a continuous `metered_gas_used` column across the activation.
#[tokio::test]
async fn builder_accepted_reports_metered_gas_equal_to_billed_gas_before_gas_limit_billing()
-> eyre::Result<()> {
    let (gas_used, metered_gas_used, has_payer_auth) =
        accepted_transfer_gas(default_node_config()).await?;
    assert_eq!(gas_used, TRANSFER_GAS);
    assert_eq!(metered_gas_used, TRANSFER_GAS);
    assert!(!has_payer_auth, "only EIP-8130 transactions report payer_auth_gas");
    Ok(())
}

/// Under gas-limit billing (`BaseFeature::GasLimitBilling`, enabled by Everest) the accepted
/// event bills the declared limit as `gas_used` while `metered_gas_used` keeps the gas the
/// transfer consumed, so one row relates limit, billed and metered gas.
#[tokio::test]
async fn builder_accepted_reports_metered_gas_below_billed_gas_under_gas_limit_billing()
-> eyre::Result<()> {
    let (gas_used, metered_gas_used, has_payer_auth) = accepted_transfer_gas(
        node_config_with_chain_spec(chain_spec_with_upgrade(BaseUpgrade::Everest)),
    )
    .await?;
    assert_eq!(gas_used, OVER_PROVISIONED_TRANSFER_GAS_LIMIT);
    assert_eq!(metered_gas_used, TRANSFER_GAS);
    assert!(!has_payer_auth, "only EIP-8130 transactions report payer_auth_gas");
    Ok(())
}
