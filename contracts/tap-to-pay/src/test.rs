extern crate std;

use super::*;
use soroban_sdk::{
    testutils::{
        storage::Instance as _, storage::Persistent as _, Address as _, Events as _, Ledger as _,
    },
    token::{StellarAssetClient, TokenClient},
    Env,
};

struct Setup<'a> {
    env: Env,
    client: TapToPayClient<'a>,
    token: TokenClient<'a>,
    collector: Address,
    payer: Address,
    recipient: Address,
}

fn setup<'a>(bps: u32) -> Setup<'a> {
    setup_in(Env::default(), bps)
}

fn setup_in<'a>(env: Env, bps: u32) -> Setup<'a> {
    env.mock_all_auths();
    let issuer = Address::generate(&env);
    let usdc = env.register_stellar_asset_contract_v2(issuer).address();
    let admin = Address::generate(&env);
    let collector = Address::generate(&env);
    let payer = Address::generate(&env);
    let recipient = Address::generate(&env);
    StellarAssetClient::new(&env, &usdc).mint(&payer, &1_000_0000000);
    let id = env.register(TapToPay, (&admin, &usdc, &collector, bps));
    let client = TapToPayClient::new(&env, &id);
    let token = TokenClient::new(&env, &usdc);
    Setup {
        env,
        client,
        token,
        collector,
        payer,
        recipient,
    }
}

#[test]
fn pay_splits_net_and_one_percent_fee() {
    let s = setup(100);
    let fee = s.client.pay(&s.payer, &s.recipient, &10_0000000, &1);
    assert_eq!(fee, 1000000);
    assert_eq!(s.token.balance(&s.recipient), 9_9000000);
    assert_eq!(s.token.balance(&s.collector), 1000000);
    assert_eq!(s.token.balance(&s.payer), 1_000_0000000 - 10_0000000);
}

#[test]
fn fee_is_correct_for_every_bps_and_amount() {
    for bps in [MIN_FEE_BPS, 80, MAX_FEE_BPS] {
        for amount in [1i128, 99, 100, 10_000, 12_3456789, 500_0000000] {
            let s = setup(bps);
            let fee = s.client.pay(&s.payer, &s.recipient, &amount, &1);
            let expected = amount * bps as i128 / 10_000;
            assert_eq!(fee, expected);
            assert_eq!(s.token.balance(&s.collector), expected);
            assert_eq!(s.token.balance(&s.recipient), amount - expected);
        }
    }
}

#[test]
fn fee_rounded_to_zero_makes_no_collector_transfer() {
    // Le frais nul n'est plus configurable, mais un micro-montant l'arrondit à 0
    // (99 × 100 / 10 000 = 0) : aucun transfert vers le collecteur.
    let s = setup(MAX_FEE_BPS);
    assert_eq!(s.client.pay(&s.payer, &s.recipient, &99, &1), 0);
    // Un seul transfert de jeton + l'événement `payment`.
    assert_eq!(s.env.events().all().events().len(), 2);
    assert_eq!(s.token.balance(&s.collector), 0);
    assert_eq!(s.token.balance(&s.recipient), 99);
}

#[test]
fn replayed_or_stale_nonce_is_rejected() {
    let s = setup(100);
    s.client.pay(&s.payer, &s.recipient, &1_0000000, &5);
    assert_eq!(
        s.client.try_pay(&s.payer, &s.recipient, &1_0000000, &5),
        Err(Ok(Error::InvalidNonce))
    );
    assert_eq!(
        s.client.try_pay(&s.payer, &s.recipient, &1_0000000, &4),
        Err(Ok(Error::InvalidNonce))
    );
    assert_eq!(
        s.client.try_pay(&s.payer, &s.recipient, &1_0000000, &0),
        Err(Ok(Error::InvalidNonce))
    );
    s.client.pay(&s.payer, &s.recipient, &1_0000000, &6);
    assert_eq!(s.client.last_nonce(&s.payer), 6);
    assert_eq!(s.token.balance(&s.recipient), 1_9800000);
}

#[test]
fn nonces_are_independent_per_payer() {
    let s = setup(100);
    let other = Address::generate(&s.env);
    StellarAssetClient::new(&s.env, &s.token.address).mint(&other, &10_0000000);
    s.client.pay(&s.payer, &s.recipient, &1_0000000, &9);
    s.client.pay(&other, &s.recipient, &1_0000000, &1);
    assert_eq!(s.client.last_nonce(&other), 1);
    assert_eq!(s.client.last_nonce(&Address::generate(&s.env)), 0);
}

#[test]
fn rejects_non_positive_amount_and_self_payment() {
    let s = setup(100);
    assert_eq!(
        s.client.try_pay(&s.payer, &s.recipient, &0, &1),
        Err(Ok(Error::InvalidAmount))
    );
    assert_eq!(
        s.client.try_pay(&s.payer, &s.recipient, &-5, &1),
        Err(Ok(Error::InvalidAmount))
    );
    assert_eq!(
        s.client.try_pay(&s.payer, &s.payer, &1_0000000, &1),
        Err(Ok(Error::SamePartyPayment))
    );
    assert_eq!(s.client.last_nonce(&s.payer), 0);
}

#[test]
fn failed_transfer_does_not_burn_the_nonce() {
    let s = setup(100);
    let broke = Address::generate(&s.env);
    // 10 = BalanceError du contrat d'actif Stellar (solde insuffisant), propagé
    // tel quel : ce n'est pas une erreur de ce contrat.
    assert_eq!(
        s.client.try_pay(&broke, &s.recipient, &1_0000000, &1),
        Err(Err(soroban_sdk::InvokeError::Contract(10)))
    );
    assert_eq!(s.client.last_nonce(&broke), 0);
}

#[test]
fn payment_event_is_published() {
    let s = setup(100);
    s.client.pay(&s.payer, &s.recipient, &10_0000000, &3);
    assert_eq!(s.env.events().all().events().len(), 3);
}

#[test]
fn admin_updates_fee_within_cap() {
    let s = setup(100);
    s.client.set_fee_bps(&75);
    assert_eq!(s.client.fee_bps(), 75);
    assert_eq!(s.client.try_set_fee_bps(&101), Err(Ok(Error::InvalidFee)));
    s.client.pay(&s.payer, &s.recipient, &10_0000000, &1);
    assert_eq!(s.token.balance(&s.collector), 750000);
}

// ---------------------------------------------------------------------------
// Autorisations réelles : aucun `mock_all_auths` ci-dessous. Chaque appel ne
// reçoit que les signatures listées par `mock_auths`, comme sur le réseau.
// ---------------------------------------------------------------------------

mod strict {
    use super::*;
    use soroban_sdk::{
        testutils::{AuthorizedFunction, AuthorizedInvocation, MockAuth, MockAuthInvoke},
        IntoVal, Symbol, Val, Vec as SVec,
    };

    pub const BALANCE: i128 = 1_000_0000000;

    pub struct Strict<'a> {
        pub env: Env,
        pub id: Address,
        pub client: TapToPayClient<'a>,
        pub token: TokenClient<'a>,
        pub usdc: Address,
        pub admin: Address,
        pub collector: Address,
        pub payer: Address,
        pub recipient: Address,
    }

    /// Exécute un appel qui doit échouer et rend le message de l'erreur de
    /// l'hôte. Les `try_*` du client réduisent un refus d'autorisation à
    /// `InvokeError::Abort`, indiscernable d'une autre trappe : on garde donc
    /// l'appel normal et on lit l'erreur exacte (type + code) qu'il lève.
    pub fn host_error<R>(f: impl FnOnce() -> R) -> std::string::String {
        let payload = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f))
            .err()
            .expect("l'appel aurait dû échouer");
        payload
            .downcast_ref::<std::string::String>()
            .cloned()
            .unwrap_or_default()
    }

    /// Vérifie que l'appel est refusé par l'hôte faute d'autorisation valide.
    pub fn assert_auth_refused<R>(f: impl FnOnce() -> R) {
        let msg = host_error(f);
        assert!(
            msg.starts_with("HostError: Error(Auth, InvalidAction)"),
            "refus d'autorisation attendu, obtenu : {}",
            msg.lines().next().unwrap_or("")
        );
    }

    pub fn sign_set_fee(env: &Env, id: &Address, signer: &Address, bps: u32) {
        env.mock_auths(&[MockAuth {
            address: signer,
            invoke: &MockAuthInvoke {
                contract: id,
                fn_name: "set_fee_bps",
                args: (bps,).into_val(env),
                sub_invokes: &[],
            },
        }]);
    }

    /// Signature complète d'un paiement : l'appel `pay` et les deux transferts
    /// (net vers le destinataire, frais vers le collecteur) qu'il déclenche.
    #[allow(clippy::too_many_arguments)]
    pub fn sign_pay(
        s: &Strict,
        signer: &Address,
        payer: &Address,
        recipient: &Address,
        amount: i128,
        nonce: u64,
        net: i128,
        fee: i128,
    ) {
        let env = &s.env;
        let to_recipient = MockAuthInvoke {
            contract: &s.usdc,
            fn_name: "transfer",
            args: (payer, recipient, net).into_val(env),
            sub_invokes: &[],
        };
        let to_collector = MockAuthInvoke {
            contract: &s.usdc,
            fn_name: "transfer",
            args: (payer, &s.collector, fee).into_val(env),
            sub_invokes: &[],
        };
        let subs = [to_recipient, to_collector];
        env.mock_auths(&[MockAuth {
            address: signer,
            invoke: &MockAuthInvoke {
                contract: &s.id,
                fn_name: "pay",
                args: (payer, recipient, amount, nonce).into_val(env),
                sub_invokes: if fee > 0 { &subs[..] } else { &subs[..1] },
            },
        }]);
    }

    pub fn pay_args(
        env: &Env,
        payer: &Address,
        recipient: &Address,
        amount: i128,
        nonce: u64,
    ) -> SVec<Val> {
        (payer, recipient, amount, nonce).into_val(env)
    }

    /// Contrat initialisé à `bps` et payeur approvisionné, chaque étape signée
    /// uniquement par la partie concernée (émetteur pour le mint, admin pour l'init).
    pub fn setup_strict<'a>(bps: u32) -> Strict<'a> {
        let env = Env::default();
        let issuer = Address::generate(&env);
        let usdc = env
            .register_stellar_asset_contract_v2(issuer.clone())
            .address();
        let admin = Address::generate(&env);
        let collector = Address::generate(&env);
        let payer = Address::generate(&env);
        let recipient = Address::generate(&env);
        env.mock_auths(&[MockAuth {
            address: &issuer,
            invoke: &MockAuthInvoke {
                contract: &usdc,
                fn_name: "mint",
                args: (&payer, BALANCE).into_val(&env),
                sub_invokes: &[],
            },
        }]);
        StellarAssetClient::new(&env, &usdc).mint(&payer, &BALANCE);
        env.mock_all_auths();
        let id = env.register(TapToPay, (&admin, &usdc, &collector, bps));
        let client = TapToPayClient::new(&env, &id);
        env.set_auths(&[]);
        let token = TokenClient::new(&env, &usdc);
        Strict {
            env,
            id,
            client,
            token,
            usdc,
            admin,
            collector,
            payer,
            recipient,
        }
    }

    pub fn expected_pay_auth(
        s: &Strict,
        amount: i128,
        nonce: u64,
        net: i128,
        fee: i128,
    ) -> (Address, AuthorizedInvocation) {
        let env = &s.env;
        (
            s.payer.clone(),
            AuthorizedInvocation {
                function: AuthorizedFunction::Contract((
                    s.id.clone(),
                    Symbol::new(env, "pay"),
                    pay_args(env, &s.payer, &s.recipient, amount, nonce),
                )),
                sub_invocations: std::vec![
                    AuthorizedInvocation {
                        function: AuthorizedFunction::Contract((
                            s.usdc.clone(),
                            Symbol::new(env, "transfer"),
                            (&s.payer, &s.recipient, net).into_val(env),
                        )),
                        sub_invocations: std::vec![],
                    },
                    AuthorizedInvocation {
                        function: AuthorizedFunction::Contract((
                            s.usdc.clone(),
                            Symbol::new(env, "transfer"),
                            (&s.payer, &s.collector, fee).into_val(env),
                        )),
                        sub_invocations: std::vec![],
                    },
                ],
            },
        )
    }
}

use strict::*;

#[test]
fn set_fee_bps_is_refused_to_anyone_but_the_admin() {
    let s = setup_strict(100);
    // Aucune signature.
    s.env.set_auths(&[]);
    assert_auth_refused(|| s.client.set_fee_bps(&75));
    // Un tiers, le collecteur ou le payeur signent exactement le bon appel :
    // refusé, aucun n'est l'admin.
    let intruder = Address::generate(&s.env);
    for other in [&intruder, &s.collector, &s.payer] {
        sign_set_fee(&s.env, &s.id, other, 75);
        assert_auth_refused(|| s.client.set_fee_bps(&75));
    }
    // L'admin a signé une autre valeur que celle exécutée : refusé.
    sign_set_fee(&s.env, &s.id, &s.admin, 80);
    assert_auth_refused(|| s.client.set_fee_bps(&75));
    assert_eq!(s.client.fee_bps(), 100);
    // L'admin signe la bonne valeur : accepté.
    sign_set_fee(&s.env, &s.id, &s.admin, 75);
    s.client.set_fee_bps(&75);
    assert_eq!(s.client.fee_bps(), 75);
}

#[test]
fn payer_must_authorize() {
    let s = setup_strict(100);
    let (amount, net, fee) = (10_0000000i128, 9_9000000i128, 1000000i128);
    let pay = || s.client.pay(&s.payer, &s.recipient, &amount, &1);
    // Aucune signature.
    s.env.set_auths(&[]);
    assert_auth_refused(pay);
    // Le destinataire, l'admin ou un tiers signent à la place du payeur.
    let intruder = Address::generate(&s.env);
    for signer in [&s.recipient, &s.admin, &intruder] {
        sign_pay(&s, signer, &s.payer, &s.recipient, amount, 1, net, fee);
        assert_auth_refused(pay);
    }
    // Le payeur a signé un autre montant que celui exécuté.
    sign_pay(
        &s,
        &s.payer,
        &s.payer,
        &s.recipient,
        1_0000000,
        1,
        9900000,
        100000,
    );
    assert_auth_refused(pay);
    // Le payeur a signé un autre destinataire.
    sign_pay(&s, &s.payer, &s.payer, &intruder, amount, 1, net, fee);
    assert_auth_refused(pay);
    // Rien n'a bougé.
    assert_eq!(s.client.last_nonce(&s.payer), 0);
    assert_eq!(s.token.balance(&s.payer), BALANCE);
    assert_eq!(s.token.balance(&s.recipient), 0);
    // Signature exacte du payeur : accepté, et c'est bien elle qui a servi.
    sign_pay(&s, &s.payer, &s.payer, &s.recipient, amount, 1, net, fee);
    assert_eq!(pay(), fee);
    assert_eq!(
        s.env.auths(),
        std::vec![expected_pay_auth(&s, amount, 1, net, fee)]
    );
    assert_eq!(s.token.balance(&s.recipient), net);
    assert_eq!(s.token.balance(&s.collector), fee);
}

#[test]
fn fee_change_after_signing_makes_the_payment_fail() {
    // Le payeur signe un paiement préparé à 100 bps ; l'admin passe à 75 bps
    // avant l'exécution : les montants des transferts ne correspondent plus à la
    // signature, le paiement échoue au lieu de débiter un autre montant.
    let s = setup_strict(100);
    sign_set_fee(&s.env, &s.id, &s.admin, 75);
    s.client.set_fee_bps(&75);
    sign_pay(
        &s,
        &s.payer,
        &s.payer,
        &s.recipient,
        10_0000000,
        1,
        9_9000000,
        1000000,
    );
    assert_auth_refused(|| s.client.pay(&s.payer, &s.recipient, &10_0000000, &1));
    assert_eq!(s.token.balance(&s.payer), BALANCE);
    assert_eq!(s.client.last_nonce(&s.payer), 0);
}

#[test]
fn fee_bps_is_bounded_by_the_contract() {
    // Plage imposée par le contrat : 75 ≤ fee_bps ≤ 100 (0,75 % à 1 %).
    for good in [75u32, 100] {
        let s = setup(good);
        assert_eq!(s.client.fee_bps(), good);
    }
    let s = setup(100);
    for bad in [0u32, 74, 101] {
        assert_eq!(s.client.try_set_fee_bps(&bad), Err(Ok(Error::InvalidFee)));
    }
    assert_eq!(s.client.fee_bps(), 100);
    s.client.set_fee_bps(&75);
    assert_eq!(s.client.fee_bps(), 75);
}

#[test]
fn instance_ttl_is_extended_by_every_state_changing_call() {
    let env = Env::default();
    // Durée de vie minimale assez longue pour que le jeton de test et les soldes
    // survivent aux avances de ledger ci-dessous ; elle reste sous le seuil
    // d'extension du contrat.
    env.ledger()
        .set_min_persistent_entry_ttl(40 * DAY_IN_LEDGERS);
    let s = setup_in(env, 100);
    let id = s.client.address.clone();
    let instance_ttl = || {
        s.env
            .as_contract(&id, || s.env.storage().instance().get_ttl())
    };
    let advance = |days: u32| {
        s.env
            .ledger()
            .with_mut(|l| l.sequence_number += days * DAY_IN_LEDGERS)
    };
    // Le constructeur porte l'instance (Admin, Usdc, FeeCollector, FeeBps) à INSTANCE_TTL.
    assert_eq!(instance_ttl(), INSTANCE_TTL);
    advance(30);
    assert_eq!(instance_ttl(), INSTANCE_TTL - 30 * DAY_IN_LEDGERS);
    // Les lectures seules ne prolongent rien.
    s.client.fee_bps();
    s.client.last_nonce(&s.payer);
    assert_eq!(instance_ttl(), INSTANCE_TTL - 30 * DAY_IN_LEDGERS);
    // `pay` la prolonge, et le nonce du payeur aussi.
    s.client.pay(&s.payer, &s.recipient, &1_0000000, &1);
    assert_eq!(instance_ttl(), INSTANCE_TTL);
    let nonce_ttl = s.env.as_contract(&id, || {
        s.env
            .storage()
            .persistent()
            .get_ttl(&DataKey::Nonce(s.payer.clone()))
    });
    assert_eq!(nonce_ttl, NONCE_TTL);
    // `set_fee_bps` la prolonge.
    advance(30);
    s.client.set_fee_bps(&75);
    assert_eq!(instance_ttl(), INSTANCE_TTL);
    // Moins d'un jour après une prolongation, pas de nouvelle écriture de TTL.
    s.env.ledger().with_mut(|l| l.sequence_number += 100);
    s.client.pay(&s.payer, &s.recipient, &1_0000000, &2);
    assert_eq!(instance_ttl(), INSTANCE_TTL - 100);
}

#[test]
fn rejects_the_contract_itself_as_recipient() {
    // Le contrat n'a aucune fonction de retrait : des fonds reçus y resteraient.
    let s = setup(100);
    let me = s.client.address.clone();
    assert_eq!(
        s.client.try_pay(&s.payer, &me, &1_0000000, &1),
        Err(Ok(Error::InvalidRecipient))
    );
    assert_eq!(s.token.balance(&me), 0);
    assert_eq!(s.token.balance(&s.payer), 1_000_0000000);
    assert_eq!(s.client.last_nonce(&s.payer), 0);
}

#[test]
fn nonce_cannot_lock_the_payer_forever() {
    let s = setup(100);
    let now_s: u64 = 1_763_200_000;
    s.env.ledger().with_mut(|l| l.timestamp = now_s);
    let now_ms = now_s * 1000;
    let pay = |nonce: u64| s.client.try_pay(&s.payer, &s.recipient, &1_0000000, &nonce);
    // u64::MAX ne laisserait aucun nonce supérieur : le payeur serait bloqué à
    // vie. Idem pour toute valeur au-delà de l'horloge du ledger + 1 h
    // (`MAX_NONCE_AHEAD_MS`), dont un horodatage en microsecondes envoyé par erreur.
    for bad in [u64::MAX, now_ms + MAX_NONCE_AHEAD_MS + 1, now_ms * 1000] {
        assert_eq!(pay(bad), Err(Ok(Error::InvalidNonce)));
    }
    assert_eq!(s.client.last_nonce(&s.payer), 0);
    // Règle attendue du backend : nonce = horodatage en ms (Date.now()),
    // strictement croissant par payeur, au plus 1 h devant le ledger.
    assert_eq!(pay(now_ms), Ok(Ok(100000)));
    assert_eq!(pay(now_ms + MAX_NONCE_AHEAD_MS), Ok(Ok(100000)));
    // Le pire cas (nonce au plafond) ne bloque le payeur que jusqu'à ce que
    // l'horloge du ledger rattrape : 1 h au plus.
    assert_eq!(
        pay(now_ms + MAX_NONCE_AHEAD_MS + 1),
        Err(Ok(Error::InvalidNonce))
    );
    s.env.ledger().with_mut(|l| l.timestamp = now_s + 1);
    assert_eq!(pay(now_ms + MAX_NONCE_AHEAD_MS + 1), Ok(Ok(100000)));
    // Les compteurs simples (1, 2, 3...) restent valides.
    let other = Address::generate(&s.env);
    StellarAssetClient::new(&s.env, &s.token.address).mint(&other, &10_0000000);
    s.client.pay(&other, &s.recipient, &1_0000000, &1);
    assert_eq!(s.client.last_nonce(&other), 1);
}

// Réentrance, débordement et rejeu : `test/security.rs`.
// Propriétés sur des valeurs tirées au hasard : `test/properties.rs`.
mod properties;
mod security;
