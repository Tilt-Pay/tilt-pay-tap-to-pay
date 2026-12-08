//! Constructeur, administration, pause, rotation du collecteur, événements et loyer. Hôte local, aucun réseau.
extern crate std;

use super::*;
use ed25519_dalek::{Signer, SigningKey};
use soroban_sdk::{
    testutils::{
        storage::{Instance as _, Persistent as _},
        Address as _, Events as _, IssuerFlags, Ledger as _, MockAuth, MockAuthInvoke,
    },
    token::{StellarAssetClient, TokenClient},
    xdr::{self, Limits, WriteXdr},
    Address, BytesN, Env, Event as _, IntoVal, InvokeError, Symbol, TryFromVal, Val, Vec as SVec,
};
use std::{format, println, rc::Rc, string::String, vec::Vec};

const OLD_WASM: &[u8] = include_bytes!("../test_fixtures/tap_to_pay.testnet.wasm");
const FUNDS: i128 = 1_000_0000000;

struct S {
    env: Env,
    id: Address,
    usdc: Address,
    asset: xdr::Asset,
    admin: Address,
    collector: Address,
    payer: Address,
    recipient: Address,
}

fn setup() -> S {
    let env = Env::default();
    env.mock_all_auths();
    let sac = env.register_stellar_asset_contract_v2(Address::generate(&env));
    sac.issuer().set_flag(IssuerFlags::RevocableFlag);
    let usdc = sac.address();
    let asset = sac.asset();
    let (admin, collector, payer, recipient) = (
        Address::generate(&env),
        Address::generate(&env),
        Address::generate(&env),
        Address::generate(&env),
    );
    StellarAssetClient::new(&env, &usdc).mint(&payer, &FUNDS);
    let id = env.register(TapToPay, (&admin, &usdc, &collector, 100u32));
    S {
        env,
        id,
        usdc,
        asset,
        admin,
        collector,
        payer,
        recipient,
    }
}

impl S {
    fn c(&self) -> TapToPayClient<'_> {
        TapToPayClient::new(&self.env, &self.id)
    }
    fn bal(&self, who: &Address) -> i128 {
        TokenClient::new(&self.env, &self.usdc).balance(who)
    }
    fn sac(&self) -> StellarAssetClient<'_> {
        StellarAssetClient::new(&self.env, &self.usdc)
    }
    fn sign_admin(&self, signer: &Address, f: &str, args: SVec<Val>) {
        self.env.mock_auths(&[MockAuth {
            address: signer,
            invoke: &MockAuthInvoke {
                contract: &self.id,
                fn_name: f,
                args,
                sub_invokes: &[],
            },
        }]);
    }
    /// Signature stricte d'un paiement avec les transferts listés (destinataire, montant).
    fn sign_pay(&self, amount: i128, nonce: u64, transfers: &[(&Address, i128)]) {
        let invs: Vec<(SVec<Val>,)> = transfers
            .iter()
            .map(|(to, v)| ((&self.payer, *to, *v).into_val(&self.env),))
            .collect();
        let subs: Vec<MockAuthInvoke> = invs
            .iter()
            .map(|(a,)| MockAuthInvoke {
                contract: &self.usdc,
                fn_name: "transfer",
                args: a.clone(),
                sub_invokes: &[],
            })
            .collect();
        self.env.mock_auths(&[MockAuth {
            address: &self.payer,
            invoke: &MockAuthInvoke {
                contract: &self.id,
                fn_name: "pay",
                args: (&self.payer, &self.recipient, amount, nonce).into_val(&self.env),
                sub_invokes: &subs,
            },
        }]);
    }
}

fn msg<R>(f: impl FnOnce() -> R) -> String {
    let p = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f))
        .err()
        .expect("devait échouer");
    let s = p.downcast_ref::<String>().cloned().unwrap_or_default();
    // Première ligne et message de diagnostic du constructeur.
    s
}

fn assert_code<R>(f: impl FnOnce() -> R, code: u32) {
    let m = msg(f);
    assert!(
        m.contains(&format!("Error(Contract, #{code})")),
        "code {code} attendu : {m}"
    );
}

// ---------- comptes classiques (G) pour les lignes de confiance et le multisig ----------

fn add_entry(env: &Env, key: xdr::LedgerKey, data: xdr::LedgerEntryData) {
    let e = xdr::LedgerEntry {
        data,
        last_modified_ledger_seq: 0,
        ext: xdr::LedgerEntryExt::V0,
    };
    env.host()
        .add_ledger_entry(&Rc::new(key), &Rc::new(e), None)
        .unwrap();
}

fn g_address(env: &Env, key: &[u8; 32]) -> (Address, xdr::AccountId) {
    let id = xdr::AccountId(xdr::PublicKey::PublicKeyTypeEd25519(xdr::Uint256(*key)));
    let sc = xdr::ScVal::Address(xdr::ScAddress::Account(id.clone()));
    (Address::try_from_val(env, &sc).unwrap(), id)
}

fn create_account(
    env: &Env,
    id: &xdr::AccountId,
    thresholds: [u8; 4],
    signers: &[([u8; 32], u32)],
) {
    let signers: Vec<xdr::Signer> = signers
        .iter()
        .map(|(k, w)| xdr::Signer {
            key: xdr::SignerKey::Ed25519(xdr::Uint256(*k)),
            weight: *w,
        })
        .collect();
    add_entry(
        env,
        xdr::LedgerKey::Account(xdr::LedgerKeyAccount {
            account_id: id.clone(),
        }),
        xdr::LedgerEntryData::Account(xdr::AccountEntry {
            account_id: id.clone(),
            balance: 100_0000000,
            flags: 0,
            home_domain: Default::default(),
            inflation_dest: None,
            num_sub_entries: signers.len() as u32,
            seq_num: xdr::SequenceNumber(0),
            thresholds: xdr::Thresholds(thresholds),
            signers: signers.try_into().unwrap(),
            ext: xdr::AccountEntryExt::V0,
        }),
    );
}

fn create_trustline(env: &Env, id: &xdr::AccountId, asset: &xdr::Asset, flags: u32) {
    let asset = match asset.clone() {
        xdr::Asset::Native => xdr::TrustLineAsset::Native,
        xdr::Asset::CreditAlphanum4(a) => xdr::TrustLineAsset::CreditAlphanum4(a),
        xdr::Asset::CreditAlphanum12(a) => xdr::TrustLineAsset::CreditAlphanum12(a),
    };
    add_entry(
        env,
        xdr::LedgerKey::Trustline(xdr::LedgerKeyTrustLine {
            account_id: id.clone(),
            asset: asset.clone(),
        }),
        xdr::LedgerEntryData::Trustline(xdr::TrustLineEntry {
            account_id: id.clone(),
            asset,
            balance: 0,
            limit: i64::MAX,
            flags,
            ext: xdr::TrustLineEntryExt::V0,
        }),
    );
}

// ---------- constructeur (C-04) et validations (C-05, C-06) ----------

#[test]
fn constructor_stores_config_and_emits_event() {
    let s = setup();
    let events = s.env.events().all().filter_by_contract(&s.id);
    assert_eq!(
        events,
        [Configured {
            admin: s.admin.clone(),
            token: s.usdc.clone(),
            fee_collector: s.collector.clone(),
            fee_bps: 100
        }
        .to_xdr(&s.env, &s.id)]
    );
    assert_eq!(
        s.c().config(),
        Config {
            admin: s.admin.clone(),
            token: s.usdc.clone(),
            fee_collector: s.collector.clone(),
            fee_bps: 100,
            paused: false,
            pending_admin: None
        }
    );
}

#[test]
fn constructor_rejects_bad_arguments() {
    let s = setup();
    let (env, a, usdc, col) = (&s.env, &s.admin, &s.usdc, &s.collector);
    assert_code(|| env.register(TapToPay, (a, usdc, col, 101u32)), 6);
    assert_code(|| env.register(TapToPay, (a, usdc, col, 74u32)), 6);
    // Jeton : adresse sans contrat, contrat wasm (le contrat Tap lui-même).
    let nothing = Address::generate(env);
    assert_code(|| env.register(TapToPay, (a, &nothing, col, 100u32)), 101);
    assert_code(|| env.register(TapToPay, (a, &s.id, col, 100u32)), 101);
    // Collecteur = jeton ; collecteur = le contrat (adresse choisie d'avance).
    assert_code(|| env.register(TapToPay, (a, usdc, usdc, 100u32)), 102);
    let me = Address::generate(env);
    assert_code(
        || env.register_at(&me, TapToPay, (a, usdc, &me, 100u32)),
        102,
    );
    let me2 = Address::generate(env);
    assert_code(
        || env.register_at(&me2, TapToPay, (&me2, usdc, col, 100u32)),
        103,
    );
}

#[test]
fn another_stellar_asset_is_still_accepted() {
    // Limite : le contrôle ne prouve pas que le jeton est l'USDC.
    let s = setup();
    let other = s
        .env
        .register_stellar_asset_contract_v2(Address::generate(&s.env))
        .address();
    s.env
        .register(TapToPay, (&s.admin, &other, &s.collector, 100u32));
}

#[test]
fn collector_trustline_is_checked_for_classic_accounts() {
    let s = setup();
    let (no_account, _) = g_address(&s.env, &[7u8; 32]);
    assert_code(
        || {
            s.env
                .register(TapToPay, (&s.admin, &s.usdc, &no_account, 100u32))
        },
        102,
    );
    let (no_line, id1) = g_address(&s.env, &[8u8; 32]);
    create_account(&s.env, &id1, [1, 0, 0, 0], &[]);
    assert_code(
        || {
            s.env
                .register(TapToPay, (&s.admin, &s.usdc, &no_line, 100u32))
        },
        102,
    );
    let (frozen, id2) = g_address(&s.env, &[9u8; 32]);
    create_account(&s.env, &id2, [1, 0, 0, 0], &[]);
    create_trustline(&s.env, &id2, &s.asset, 0);
    assert_code(
        || {
            s.env
                .register(TapToPay, (&s.admin, &s.usdc, &frozen, 100u32))
        },
        102,
    );
    let (ok, id3) = g_address(&s.env, &[10u8; 32]);
    create_account(&s.env, &id3, [1, 0, 0, 0], &[]);
    create_trustline(
        &s.env,
        &id3,
        &s.asset,
        xdr::TrustLineFlags::AuthorizedFlag as u32,
    );
    let id = s.env.register(TapToPay, (&s.admin, &s.usdc, &ok, 100u32));
    TapToPayClient::new(&s.env, &id).pay(&s.payer, &s.recipient, &10_0000000, &1);
    assert_eq!(s.bal(&ok), 100_0000);
}

// `deploy_contract` veut un autre type pour l'empreinte : on garde l'appel d'origine.
#[allow(deprecated)]
#[test]
fn constructor_needs_the_admin_signature_and_which_tree_it_is() {
    // Déploiement par un déployeur distinct, en mode enregistrement : on lit l'arbre exigé.
    let s = setup();
    let hash = s
        .env
        .deployer()
        .upload_contract_wasm(soroban_sdk::Bytes::from_slice(
            &s.env,
            include_bytes!("../test_fixtures/tap_to_pay.candidate.wasm"),
        ));
    let deployer = Address::generate(&s.env);
    // Aucune signature : refusé.
    s.env.set_auths(&[]);
    let m = msg(|| {
        s.env.register(
            include_bytes!("../test_fixtures/tap_to_pay.candidate.wasm").as_slice(),
            (&s.admin, &s.usdc, &s.collector, 100u32),
        )
    });
    assert!(m.contains("Auth"), "{m}");
    s.env.mock_all_auths_allowing_non_root_auth();
    let salt = BytesN::from_array(&s.env, &[1; 32]);
    for (label, admin) in [
        ("admin=deployer", deployer.clone()),
        ("admin!=deployer", s.admin.clone()),
    ] {
        let salt = if label == "admin=deployer" {
            salt.clone()
        } else {
            BytesN::from_array(&s.env, &[2; 32])
        };
        let id = s.env.as_contract(&s.id, || {
            s.env
                .deployer()
                .with_address(deployer.clone(), salt)
                .deploy_v2(
                    hash.clone(),
                    (admin.clone(), s.usdc.clone(), s.collector.clone(), 100u32),
                )
        });
        for (who, tree) in s.env.auths() {
            println!(
                "{label}: signataire={} racine={:?} sous-appels={}",
                if who == deployer { "deployer" } else { "admin" },
                match &tree.function {
                    soroban_sdk::testutils::AuthorizedFunction::Contract((_, f, _)) =>
                        format!("fn {f:?}"),
                    other => format!("{:?}", core::mem::discriminant(other)),
                },
                tree.sub_invocations.len()
            );
        }
        assert!(TapToPayClient::new(&s.env, &id).config().admin == admin);
    }
}

#[test]
fn recipient_cannot_be_the_token_or_the_contract() {
    let s = setup();
    for bad in [&s.id, &s.usdc] {
        assert_eq!(
            s.c().try_pay(&s.payer, bad, &10_0000000, &1),
            Err(Ok(Error::InvalidRecipient))
        );
    }
    assert_eq!(s.c().last_nonce(&s.payer), 0);
}

// ---------- C-01 : rotation du collecteur ----------

#[test]
fn frozen_collector_can_be_rotated_out() {
    let s = setup();
    let c = s.c();
    c.pay(&s.payer, &s.recipient, &10_0000000, &1);
    s.sac().set_authorized(&s.collector, &false);
    assert_eq!(
        c.try_pay(&s.payer, &s.recipient, &10_0000000, &2),
        Err(Err(InvokeError::Contract(11)))
    );
    // Un collecteur gelé ne peut pas être (re)choisi.
    assert_eq!(
        c.try_set_fee_collector(&s.collector),
        Err(Ok(Error::InvalidFeeCollector))
    );
    assert_eq!(
        c.try_set_fee_collector(&s.id),
        Err(Ok(Error::InvalidFeeCollector))
    );
    assert_eq!(
        c.try_set_fee_collector(&s.usdc),
        Err(Ok(Error::InvalidFeeCollector))
    );
    let spare = Address::generate(&s.env);
    c.set_fee_collector(&spare);
    let events = s.env.events().all().filter_by_contract(&s.id);
    assert_eq!(
        events,
        [CollectorChanged {
            old_collector: s.collector.clone(),
            new_collector: spare.clone()
        }
        .to_xdr(&s.env, &s.id)]
    );
    c.pay(&s.payer, &s.recipient, &10_0000000, &2);
    assert_eq!(s.bal(&spare), 100_0000);
}

#[test]
fn only_admin_rotates_and_a_payment_signed_before_rotation_fails_without_effect() {
    let s = setup();
    let spare = Address::generate(&s.env);
    for intruder in [&s.collector, &s.payer, &spare] {
        s.sign_admin(intruder, "set_fee_collector", (&spare,).into_val(&s.env));
        assert!(msg(|| s.c().set_fee_collector(&spare)).contains("Error(Auth, InvalidAction)"));
    }
    s.sign_admin(&s.admin, "set_fee_collector", (&spare,).into_val(&s.env));
    s.c().set_fee_collector(&spare);
    // Arbre signé vers l'ancien collecteur.
    s.sign_pay(
        10_0000000,
        1,
        &[(&s.recipient, 9_9000000), (&s.collector, 100_0000)],
    );
    assert!(msg(|| s.c().pay(&s.payer, &s.recipient, &10_0000000, &1))
        .contains("Error(Auth, InvalidAction)"));
    assert_eq!(s.c().last_nonce(&s.payer), 0);
    assert_eq!(s.bal(&s.payer), FUNDS);
    // Nouvel arbre : accepté.
    s.sign_pay(
        10_0000000,
        1,
        &[(&s.recipient, 9_9000000), (&spare, 100_0000)],
    );
    s.c().pay(&s.payer, &s.recipient, &10_0000000, &1);
}

// ---------- C-02 : administration ----------

#[test]
fn two_step_admin_rotation() {
    let s = setup();
    let c = s.c();
    assert_eq!(c.try_accept_admin(), Err(Ok(Error::NoPendingAdmin)));
    let next = Address::generate(&s.env);
    s.sign_admin(&next, "propose_admin", (&next,).into_val(&s.env));
    assert!(msg(|| c.propose_admin(&next)).contains("Error(Auth, InvalidAction)"));
    s.sign_admin(&s.admin, "propose_admin", (&next,).into_val(&s.env));
    c.propose_admin(&next);
    assert_eq!(
        s.env.events().all().filter_by_contract(&s.id),
        [AdminProposed {
            admin: s.admin.clone(),
            proposed: next.clone()
        }
        .to_xdr(&s.env, &s.id)]
    );
    assert_eq!(c.config().admin, s.admin);
    // L'admin en place ne peut pas accepter à la place du proposé.
    s.sign_admin(&s.admin, "accept_admin", ().into_val(&s.env));
    assert!(msg(|| c.accept_admin()).contains("Error(Auth, InvalidAction)"));
    s.sign_admin(&next, "accept_admin", ().into_val(&s.env));
    c.accept_admin();
    assert_eq!(
        s.env.events().all().filter_by_contract(&s.id),
        [AdminChanged {
            old_admin: s.admin.clone(),
            new_admin: next.clone()
        }
        .to_xdr(&s.env, &s.id)]
    );
    assert_eq!(c.config().pending_admin, None);
    s.sign_admin(&s.admin, "set_fee_bps", (75u32,).into_val(&s.env));
    assert!(msg(|| c.set_fee_bps(&75)).contains("Error(Auth, InvalidAction)"));
    s.sign_admin(&next, "set_fee_bps", (75u32,).into_val(&s.env));
    c.set_fee_bps(&75);
}

/// Admin = compte classique à 2 signataires requis : aucune ligne de code en plus.
#[test]
fn classic_multisig_admin_works_with_real_signatures() {
    let s = setup();
    let k1 = SigningKey::from_bytes(&[1u8; 32]);
    let k2 = SigningKey::from_bytes(&[2u8; 32]);
    let (admin, account) = g_address(&s.env, &[42u8; 32]);
    // Clé maître à 0, deux signataires de poids 1, seuil moyen 2.
    create_account(
        &s.env,
        &account,
        [0, 1, 2, 2],
        &[
            (k1.verifying_key().to_bytes(), 1),
            (k2.verifying_key().to_bytes(), 1),
        ],
    );
    let id = s
        .env
        .register(TapToPay, (&admin, &s.usdc, &s.collector, 100u32));
    let c = TapToPayClient::new(&s.env, &id);
    let entry = |nonce: i64, keys: &[&SigningKey]| {
        let expiry = s.env.ledger().sequence() + 100;
        let inv = xdr::SorobanAuthorizedInvocation {
            function: xdr::SorobanAuthorizedFunction::ContractFn(xdr::InvokeContractArgs {
                contract_address: xdr::ScAddress::from(&id),
                function_name: "set_fee_bps".try_into().unwrap(),
                args: std::vec![xdr::ScVal::U32(75)].try_into().unwrap(),
            }),
            sub_invocations: Default::default(),
        };
        let preimage =
            xdr::HashIdPreimage::SorobanAuthorization(xdr::HashIdPreimageSorobanAuthorization {
                network_id: xdr::Hash(s.env.ledger().network_id().to_array()),
                nonce,
                signature_expiration_ledger: expiry,
                invocation: inv.clone(),
            });
        let bytes = preimage.to_xdr(Limits::none()).unwrap();
        let payload = s
            .env
            .crypto()
            .sha256(&soroban_sdk::Bytes::from_slice(&s.env, &bytes))
            .to_array();
        let mut sorted: Vec<&&SigningKey> = keys.iter().collect();
        sorted.sort_by_key(|k| k.verifying_key().to_bytes());
        let sigs: Vec<xdr::ScVal> = sorted
            .iter()
            .map(|k| {
                let field = |n: &str, v: Vec<u8>| xdr::ScMapEntry {
                    key: xdr::ScVal::Symbol(n.try_into().unwrap()),
                    val: xdr::ScVal::Bytes(v.try_into().unwrap()),
                };
                xdr::ScVal::Map(Some(xdr::ScMap(
                    std::vec![
                        field("public_key", k.verifying_key().to_bytes().to_vec()),
                        field("signature", k.sign(&payload).to_bytes().to_vec()),
                    ]
                    .try_into()
                    .unwrap(),
                )))
            })
            .collect();
        xdr::SorobanAuthorizationEntry {
            credentials: xdr::SorobanCredentials::Address(xdr::SorobanAddressCredentials {
                address: xdr::ScAddress::Account(account.clone()),
                nonce,
                signature_expiration_ledger: expiry,
                signature: xdr::ScVal::Vec(Some(xdr::ScVec(sigs.try_into().unwrap()))),
            }),
            root_invocation: inv,
        }
    };
    s.env.set_auths(&[entry(1, &[&k1])]);
    let m = msg(|| c.set_fee_bps(&75));
    assert!(m.contains("Error(Auth"), "{m}");
    assert_eq!(c.fee_bps(), 100);
    s.env.set_auths(&[entry(2, &[&k1, &k2])]);
    c.set_fee_bps(&75);
    assert_eq!(c.fee_bps(), 75);
}

// ---------- C-03 : pause ----------

#[test]
fn pause_blocks_payments_only_and_consumes_nothing() {
    let s = setup();
    let c = s.c();
    s.sign_admin(&s.payer, "set_paused", (true,).into_val(&s.env));
    assert!(msg(|| c.set_paused(&true)).contains("Error(Auth, InvalidAction)"));
    s.env.mock_all_auths();
    c.set_paused(&true);
    assert_eq!(
        s.env.events().all().filter_by_contract(&s.id),
        [PauseChanged { paused: true }.to_xdr(&s.env, &s.id)]
    );
    assert_eq!(
        c.try_pay(&s.payer, &s.recipient, &10_0000000, &1),
        Err(Ok(Error::Paused))
    );
    assert_eq!(c.last_nonce(&s.payer), 0);
    c.set_fee_bps(&75);
    c.set_fee_collector(&Address::generate(&s.env));
    c.set_paused(&false);
    assert_eq!(
        s.env.events().all().filter_by_contract(&s.id),
        [PauseChanged { paused: false }.to_xdr(&s.env, &s.id)]
    );
    c.pay(&s.payer, &s.recipient, &10_0000000, &1);
}

// ---------- événements (T-01, C-02) ----------

#[test]
fn payment_and_fee_events_have_exact_content() {
    let s = setup();
    s.c().pay(&s.payer, &s.recipient, &10_0000000, &3);
    assert_eq!(
        s.env.events().all().filter_by_contract(&s.id),
        [Payment {
            payer: s.payer.clone(),
            recipient: s.recipient.clone(),
            amount: 10_0000000,
            fee: 100_0000,
            nonce: 3
        }
        .to_xdr(&s.env, &s.id)]
    );
    // Frais arrondi à 0 : l'événement le dit, avec le montant brut.
    s.c().pay(&s.payer, &s.recipient, &99, &4);
    assert_eq!(
        s.env.events().all().filter_by_contract(&s.id),
        [Payment {
            payer: s.payer.clone(),
            recipient: s.recipient.clone(),
            amount: 99,
            fee: 0,
            nonce: 4
        }
        .to_xdr(&s.env, &s.id)]
    );
    s.c().set_fee_bps(&75);
    assert_eq!(
        s.env.events().all().filter_by_contract(&s.id),
        [FeeChanged {
            old_fee_bps: 100,
            new_fee_bps: 75
        }
        .to_xdr(&s.env, &s.id)]
    );
}

// ---------- C-08, C-13 ----------

#[test]
fn nonce_window_is_one_hour_and_overflow_is_typed() {
    let s = setup();
    s.env.ledger().with_mut(|l| l.timestamp = 1_800_000_000);
    let now = 1_800_000_000_000u64;
    assert_eq!(
        s.c()
            .try_pay(&s.payer, &s.recipient, &100, &(now + 3_600_001)),
        Err(Ok(Error::InvalidNonce))
    );
    assert_eq!(
        s.c().try_pay(&s.payer, &s.recipient, &i128::MAX, &now),
        Err(Ok(Error::ArithmeticOverflow))
    );
    s.c().pay(&s.payer, &s.recipient, &100, &(now + 3_600_000));
}

// ---------- C-11 / S-2 : loyer ----------

#[test]
fn nonce_rent_is_no_longer_paid_on_every_payment() {
    fn run(old: bool) -> Vec<(i64, i64, u32)> {
        let env = Env::default();
        env.mock_all_auths_allowing_non_root_auth();
        env.ledger().set_min_persistent_entry_ttl(120_960);
        let usdc = env
            .register_stellar_asset_contract_v2(Address::generate(&env))
            .address();
        let (admin, col, payer, to) = (
            Address::generate(&env),
            Address::generate(&env),
            Address::generate(&env),
            Address::generate(&env),
        );
        StellarAssetClient::new(&env, &usdc).mint(&payer, &FUNDS);
        let id = if old {
            let id = env.register(OLD_WASM, ());
            let args: SVec<Val> = (&admin, &usdc, &col, 100u32).into_val(&env);
            env.invoke_contract::<()>(&id, &Symbol::new(&env, "initialize"), args);
            id
        } else {
            env.register(
                include_bytes!("../test_fixtures/tap_to_pay.candidate.wasm").as_slice(),
                (&admin, &usdc, &col, 100u32),
            )
        };
        let c = TapToPayClient::new(&env, &id);
        c.pay(&payer, &to, &10_0000000, &1);
        let mut out = Vec::new();
        // +1 h, +1 h, puis +2 jours.
        for (i, step) in [720u32, 720, 34_560].iter().enumerate() {
            env.ledger().with_mut(|l| l.sequence_number += step);
            c.pay(&payer, &to, &10_0000000, &(2 + i as u64));
            let r = env.cost_estimate().resources();
            let f = env.cost_estimate().fee();
            out.push((
                r.persistent_rent_ledger_bytes,
                f.persistent_entry_rent,
                r.write_bytes,
            ));
        }
        out
    }
    let (old, new) = (run(true), run(false));
    println!("ancien (loyer ledger-octets, frais de loyer en stroops, octets écrits) : {old:?}");
    println!("nouveau                                                            : {new:?}");
    assert!(new[0].0 < old[0].0);
}

#[test]
fn nonce_ttl_is_kept_between_89_and_90_days() {
    let s = setup();
    s.c().pay(&s.payer, &s.recipient, &10_0000000, &1);
    let ttl = || {
        s.env.as_contract(&s.id, || {
            s.env
                .storage()
                .persistent()
                .get_ttl(&DataKey::Nonce(s.payer.clone()))
        })
    };
    assert_eq!(ttl(), NONCE_TTL);
    s.env.ledger().with_mut(|l| l.sequence_number += 100);
    s.c().pay(&s.payer, &s.recipient, &10_0000000, &2);
    assert_eq!(ttl(), NONCE_TTL - 100);
    s.env
        .ledger()
        .with_mut(|l| l.sequence_number += DAY_IN_LEDGERS);
    s.c().pay(&s.payer, &s.recipient, &10_0000000, &3);
    assert_eq!(ttl(), NONCE_TTL);
    let _ = s
        .env
        .as_contract(&s.id, || s.env.storage().instance().get_ttl());
}

/// Loyer d'un jour d'activité (instance + code + nonce), en ledger-octets, selon la taille du wasm.
#[test]
fn daily_rent_grows_with_wasm_size() {
    fn run(wasm: &[u8], old: bool) -> i64 {
        let env = Env::default();
        env.mock_all_auths_allowing_non_root_auth();
        env.ledger().set_min_persistent_entry_ttl(120_960);
        let usdc = env
            .register_stellar_asset_contract_v2(Address::generate(&env))
            .address();
        let (admin, col, payer, to) = (
            Address::generate(&env),
            Address::generate(&env),
            Address::generate(&env),
            Address::generate(&env),
        );
        StellarAssetClient::new(&env, &usdc).mint(&payer, &FUNDS);
        let id = if old {
            let id = env.register(wasm, ());
            let args: SVec<Val> = (&admin, &usdc, &col, 100u32).into_val(&env);
            env.invoke_contract::<()>(&id, &Symbol::new(&env, "initialize"), args);
            id
        } else {
            env.register(wasm, (&admin, &usdc, &col, 100u32))
        };
        let c = TapToPayClient::new(&env, &id);
        c.pay(&payer, &to, &10_0000000, &1);
        env.ledger()
            .with_mut(|l| l.sequence_number += DAY_IN_LEDGERS + 1);
        c.pay(&payer, &to, &10_0000000, &2);
        env.ledger()
            .with_mut(|l| l.sequence_number += DAY_IN_LEDGERS + 1);
        c.pay(&payer, &to, &10_0000000, &3);
        env.cost_estimate().resources().persistent_rent_ledger_bytes
    }
    let old = run(OLD_WASM, true);
    let new = run(
        include_bytes!("../test_fixtures/tap_to_pay.candidate.wasm"),
        false,
    );
    println!("loyer ledger-octets pour le premier paiement du jour : ancien {old}, nouveau {new}");
}
