//! Preuves de sécurité : réentrance, débordement d'entier, rejeu.
//!
//! Chaque scénario tourne deux fois : sur le code source du dépôt (`Native`) et
//! sur le wasm candidat (`Wasm`, construction conservée dans `test_fixtures/`,
//! empreinte vérifiée par un test). Ce wasm n'est pas déployé.

extern crate std;

use super::strict::{assert_auth_refused, host_error};
use super::*;
use soroban_sdk::{
    token::{StellarAssetClient, TokenClient},
    Address, Bytes, Env, IntoVal, Symbol, Val, Vec as SVec,
};
use std::format;

const CANDIDATE_WASM: &[u8] = include_bytes!("../../test_fixtures/tap_to_pay.candidate.wasm");
/// SHA-256 du wasm candidat (non déployé), copie de la construction de ce commit : `make fixture` le rafraîchit.
const CANDIDATE_WASM_SHA256: &str =
    "07b9de9b88be4921a8d0de635de29488dce464f2479d9d2ec1c903d1d4ecb234";

#[derive(Clone, Copy, Debug)]
enum Target {
    Native,
    Wasm,
}

const TARGETS: [Target; 2] = [Target::Native, Target::Wasm];

/// Contrat construit sur le jeton `usdc`.
fn deploy_on<'a>(
    env: &Env,
    target: Target,
    usdc: &Address,
    collector: &Address,
    bps: u32,
) -> TapToPayClient<'a> {
    let admin = Address::generate(env);
    // Wasm : l'autorisation de l'admin dans le constructeur n'est pas à la racine.
    env.mock_all_auths_allowing_non_root_auth();
    let id = match target {
        Target::Native => env.register(TapToPay, (&admin, usdc, collector, bps)),
        Target::Wasm => env.register(CANDIDATE_WASM, (&admin, usdc, collector, bps)),
    };
    TapToPayClient::new(env, &id)
}

fn new_sac(env: &Env) -> Address {
    env.register_stellar_asset_contract_v2(Address::generate(env))
        .address()
}

#[test]
fn wasm_fixture_is_the_recorded_candidate() {
    let env = Env::default();
    let digest = env
        .crypto()
        .sha256(&Bytes::from_slice(&env, CANDIDATE_WASM))
        .to_array();
    let hex: std::string::String = digest.iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(hex, CANDIDATE_WASM_SHA256);
}

// ---------------------------------------------------------------------------
// Réentrance
// ---------------------------------------------------------------------------

/// Jeton hostile : à chaque `transfer`, il tente de rappeler un contrat.
mod hostile_token {
    use soroban_sdk::{
        contract, contractimpl, contracttype, Address, Env, Error, Symbol, Val, Vec,
    };

    /// Appel à rejouer depuis l'intérieur de `transfer`.
    #[contracttype]
    #[derive(Clone)]
    pub struct Callback {
        pub target: Address,
        pub function: Symbol,
        pub args: Vec<Val>,
        /// `true` : l'échec du rappel fait échouer le transfert (donc le
        /// paiement). `false` : le jeton avale l'erreur et continue.
        pub propagate: bool,
    }

    #[contracttype]
    enum Key {
        Callback,
        Attempts,
        Errors,
        Transfers,
    }

    #[contract]
    pub struct HostileToken;

    #[contractimpl]
    impl HostileToken {
        pub fn arm(env: Env, callback: Callback) {
            env.storage().instance().set(&Key::Callback, &callback);
        }

        pub fn transfer(env: Env, from: Address, to: Address, amount: i128) {
            let s = env.storage().instance();
            let mut transfers: Vec<(Address, Address, i128)> =
                s.get(&Key::Transfers).unwrap_or(Vec::new(&env));
            transfers.push_back((from, to, amount));
            s.set(&Key::Transfers, &transfers);
            let Some(cb) = s.get::<_, Callback>(&Key::Callback) else {
                return;
            };
            let attempts: u32 = s.get(&Key::Attempts).unwrap_or(0);
            s.set(&Key::Attempts, &(attempts + 1));
            if cb.propagate {
                env.invoke_contract::<Val>(&cb.target, &cb.function, cb.args);
            } else if let Err(e) =
                env.try_invoke_contract::<Val, Error>(&cb.target, &cb.function, cb.args)
            {
                let mut errors: Vec<Error> = s.get(&Key::Errors).unwrap_or(Vec::new(&env));
                errors.push_back(e.expect("erreur de l'hôte"));
                s.set(&Key::Errors, &errors);
            }
        }

        /// Nombre de rappels tentés.
        pub fn attempts(env: Env) -> u32 {
            env.storage().instance().get(&Key::Attempts).unwrap_or(0)
        }

        /// Erreurs reçues par les rappels refusés (mode `propagate: false`).
        pub fn errors(env: Env) -> Vec<Error> {
            env.storage()
                .instance()
                .get(&Key::Errors)
                .unwrap_or(Vec::new(&env))
        }

        pub fn transfers(env: Env) -> Vec<(Address, Address, i128)> {
            env.storage()
                .instance()
                .get(&Key::Transfers)
                .unwrap_or(Vec::new(&env))
        }
    }
}

/// Intermédiaire : rappel indirect (jeton -> relais -> contrat).
mod relay {
    use soroban_sdk::{contract, contractimpl, Address, Env, Symbol, Val, Vec};

    #[contract]
    pub struct Relay;

    #[contractimpl]
    impl Relay {
        pub fn forward(env: Env, target: Address, function: Symbol, args: Vec<Val>) {
            env.invoke_contract::<Val>(&target, &function, args);
        }
    }
}

use hostile_token::{Callback, HostileToken, HostileTokenClient};

/// Erreur de l'hôte quand un contrat déjà dans la pile d'appels est rappelé.
fn reentry_error() -> soroban_sdk::Error {
    soroban_sdk::Error::from_type_and_code(
        soroban_sdk::xdr::ScErrorType::Context,
        soroban_sdk::xdr::ScErrorCode::InvalidAction,
    )
}

struct Hostile<'a> {
    env: Env,
    client: TapToPayClient<'a>,
    token: HostileTokenClient<'a>,
    payer: Address,
    recipient: Address,
    collector: Address,
}

fn hostile_setup<'a>(target: Target) -> Hostile<'a> {
    let env = Env::default();
    env.mock_all_auths_allowing_non_root_auth();
    let usdc = env.register(HostileToken, ());
    let collector = Address::generate(&env);
    let sac = new_sac(&env);
    let client = deploy_on(&env, target, &sac, &collector, 100);
    env.as_contract(&client.address, || {
        env.storage().instance().set(&DataKey::Usdc, &usdc)
    });
    let payer = Address::generate(&env);
    let recipient = Address::generate(&env);
    let token = HostileTokenClient::new(&env, &usdc);
    Hostile {
        env,
        client,
        token,
        payer,
        recipient,
        collector,
    }
}

/// Les appels que le jeton hostile tente sur le contrat en cours d'exécution.
fn callbacks(h: &Hostile) -> [(&'static str, SVec<Val>); 5] {
    let env = &h.env;
    let pay =
        |nonce: u64| -> SVec<Val> { (&h.payer, &h.recipient, 10_0000000i128, nonce).into_val(env) };
    [
        // Le même paiement, même nonce.
        ("pay", pay(1)),
        // Un second paiement avec un nonce neuf.
        ("pay", pay(2)),
        // Administration et lectures : refusées elles aussi.
        ("set_fee_bps", (75u32,).into_val(env)),
        ("fee_bps", SVec::new(env)),
        ("last_nonce", (&h.payer,).into_val(env)),
    ]
}

#[test]
fn hostile_token_cannot_reenter_the_contract() {
    for target in TARGETS {
        for case in 0..5 {
            let h = hostile_setup(target);
            let (function, args) = callbacks(&h)[case].clone();
            h.token.arm(&Callback {
                target: h.client.address.clone(),
                function: Symbol::new(&h.env, function),
                args,
                propagate: false,
            });
            // Le jeton avale l'erreur : le paiement extérieur se termine.
            assert_eq!(
                h.client.pay(&h.payer, &h.recipient, &10_0000000, &1),
                1000000
            );
            // Un rappel par transfert (net puis frais), tous deux refusés par l'hôte.
            assert_eq!(h.token.attempts(), 2, "{target:?} {function}");
            assert_eq!(
                h.token.errors(),
                soroban_sdk::vec![&h.env, reentry_error(), reentry_error()],
                "{target:?} {function}"
            );
            // Exactement un paiement : deux transferts, un seul nonce, frais inchangés.
            assert_eq!(
                h.token.transfers(),
                soroban_sdk::vec![
                    &h.env,
                    (h.payer.clone(), h.recipient.clone(), 9_9000000i128),
                    (h.payer.clone(), h.collector.clone(), 1000000i128),
                ]
            );
            assert_eq!(h.client.last_nonce(&h.payer), 1);
            assert_eq!(h.client.fee_bps(), 100);
        }
    }
}

#[test]
fn hostile_token_that_propagates_reentry_failure_rolls_everything_back() {
    for target in TARGETS {
        let h = hostile_setup(target);
        let (function, args) = callbacks(&h)[1].clone();
        h.token.arm(&Callback {
            target: h.client.address.clone(),
            function: Symbol::new(&h.env, function),
            args,
            propagate: true,
        });
        let msg = host_error(|| h.client.pay(&h.payer, &h.recipient, &10_0000000, &1));
        assert!(
            msg.starts_with("HostError: Error(Context, InvalidAction)"),
            "{target:?} : {}",
            msg.lines().next().unwrap_or("")
        );
        assert!(
            msg.contains("Contract re-entry is not allowed"),
            "{target:?}"
        );
        // Rien n'est resté : ni transfert, ni nonce consommé.
        assert_eq!(h.token.transfers().len(), 0);
        assert_eq!(h.client.last_nonce(&h.payer), 0);
    }
}

#[test]
fn hostile_token_cannot_reenter_through_an_intermediate_contract() {
    for target in TARGETS {
        let h = hostile_setup(target);
        let relay = h.env.register(relay::Relay, ());
        let (function, args) = callbacks(&h)[1].clone();
        let forward: SVec<Val> =
            (&h.client.address, Symbol::new(&h.env, function), args).into_val(&h.env);
        h.token.arm(&Callback {
            target: relay,
            function: Symbol::new(&h.env, "forward"),
            args: forward,
            propagate: true,
        });
        let msg = host_error(|| h.client.pay(&h.payer, &h.recipient, &10_0000000, &1));
        assert!(
            msg.contains("Contract re-entry is not allowed"),
            "{target:?}"
        );
        assert_eq!(h.token.transfers().len(), 0);
        assert_eq!(h.client.last_nonce(&h.payer), 0);
    }
}

/// Témoin : le même rappel, vers une AUTRE instance absente de la pile, réussit.
/// Les refus ci-dessus viennent donc de la réentrance, pas des arguments ni des
/// autorisations.
#[test]
fn the_same_callback_succeeds_on_an_instance_that_is_not_on_the_stack() {
    for target in TARGETS {
        let h = hostile_setup(target);
        let sac = new_sac(&h.env);
        StellarAssetClient::new(&h.env, &sac).mint(&h.payer, &100_0000000);
        let other = deploy_on(&h.env, target, &sac, &h.collector, 100);
        let (function, args) = callbacks(&h)[1].clone();
        h.token.arm(&Callback {
            target: other.address.clone(),
            function: Symbol::new(&h.env, function),
            args,
            propagate: false,
        });
        // Un seul transfert côté jeton hostile (montant dont le frais s'arrondit à 0),
        // donc un seul rappel.
        h.client.pay(&h.payer, &h.recipient, &99, &1);
        assert_eq!(h.token.attempts(), 1);
        assert_eq!(h.token.errors().len(), 0, "{target:?}");
        assert_eq!(other.last_nonce(&h.payer), 2);
        assert_eq!(
            TokenClient::new(&h.env, &sac).balance(&h.recipient),
            9_9000000
        );
    }
}

/// Compte-contrat sonde : accepte toute signature (compte de test) et, pendant
/// `__check_auth`, tente de rappeler le contrat qui demande l'autorisation.
mod probe_account {
    use soroban_sdk::{
        auth::{Context, CustomAccountInterface},
        contract, contractimpl, contracttype,
        crypto::Hash,
        Address, Env, Error, Symbol, Val, Vec,
    };

    #[contracttype]
    enum Key {
        Callback,
        Errors,
    }

    #[contract]
    pub struct ProbeAccount;

    #[contractimpl]
    impl ProbeAccount {
        pub fn arm(env: Env, target: Address, function: Symbol, args: Vec<Val>) {
            env.storage()
                .instance()
                .set(&Key::Callback, &(target, function, args));
        }

        /// Erreurs reçues par le rappel. Rendues dans un `Vec` : l'hôte traite
        /// une valeur de retour qui EST une erreur comme un échec de l'appel.
        pub fn errors(env: Env) -> Vec<Error> {
            env.storage()
                .instance()
                .get(&Key::Errors)
                .unwrap_or(Vec::new(&env))
        }
    }

    #[contractimpl]
    impl CustomAccountInterface for ProbeAccount {
        type Signature = ();
        type Error = Error;

        fn __check_auth(
            env: Env,
            _payload: Hash<32>,
            _signature: (),
            _contexts: Vec<Context>,
        ) -> Result<(), Error> {
            let s = env.storage().instance();
            if let Some((target, function, args)) =
                s.get::<_, (Address, Symbol, Vec<Val>)>(&Key::Callback)
            {
                if let Err(e) = env.try_invoke_contract::<Val, Error>(&target, &function, args) {
                    let errors = soroban_sdk::vec![&env, e.expect("erreur de l'hôte")];
                    s.set(&Key::Errors, &errors);
                }
            }
            Ok(())
        }
    }
}

use probe_account::{ProbeAccount, ProbeAccountClient};

mod entry {
    use super::std::{self, vec::Vec};
    use soroban_sdk::{
        xdr::{
            InvokeContractArgs, ScAddress, ScVal, SorobanAddressCredentials,
            SorobanAuthorizationEntry, SorobanAuthorizedFunction, SorobanAuthorizedInvocation,
            SorobanCredentials,
        },
        Address, Env, IntoVal, TryFromVal, Val, Vec as SVec,
    };

    fn invocation(
        env: &Env,
        contract: &Address,
        function: &str,
        args: SVec<Val>,
        subs: Vec<SorobanAuthorizedInvocation>,
    ) -> SorobanAuthorizedInvocation {
        let args: Vec<ScVal> = args
            .iter()
            .map(|v| ScVal::try_from_val(env, &v).unwrap())
            .collect();
        SorobanAuthorizedInvocation {
            function: SorobanAuthorizedFunction::ContractFn(InvokeContractArgs {
                contract_address: ScAddress::from(contract),
                function_name: function.try_into().unwrap(),
                args: args.try_into().unwrap(),
            }),
            sub_invocations: subs.try_into().unwrap(),
        }
    }

    /// Autorisation d'un compte-contrat pour un `pay` précis (appel racine et
    /// deux transferts), identifiée par le nonce d'autorisation `auth_nonce`.
    #[allow(clippy::too_many_arguments)]
    pub fn pay_entry(
        env: &Env,
        auth_nonce: i64,
        contract: &Address,
        usdc: &Address,
        collector: &Address,
        payer: &Address,
        recipient: &Address,
        amount: i128,
        nonce: u64,
    ) -> SorobanAuthorizationEntry {
        let fee = amount / 100;
        let net = amount - fee;
        let subs = std::vec![
            invocation(
                env,
                usdc,
                "transfer",
                (payer, recipient, net).into_val(env),
                Vec::new()
            ),
            invocation(
                env,
                usdc,
                "transfer",
                (payer, collector, fee).into_val(env),
                Vec::new()
            ),
        ];
        SorobanAuthorizationEntry {
            credentials: SorobanCredentials::Address(SorobanAddressCredentials {
                address: ScAddress::from(payer),
                nonce: auth_nonce,
                signature_expiration_ledger: env.ledger().sequence() + 100,
                signature: ScVal::Void,
            }),
            root_invocation: invocation(
                env,
                contract,
                "pay",
                (payer, recipient, amount, nonce).into_val(env),
                subs,
            ),
        }
    }
}

struct Account<'a> {
    env: Env,
    client: TapToPayClient<'a>,
    usdc: Address,
    token: TokenClient<'a>,
    payer: Address,
    recipient: Address,
    collector: Address,
}

/// Payeur = compte-contrat. Après la mise en place, plus aucune autorisation
/// simulée : seules les entrées passées à `set_auths` comptent.
fn account_setup<'a>(target: Target) -> Account<'a> {
    let env = Env::default();
    env.mock_all_auths();
    let usdc = new_sac(&env);
    let collector = Address::generate(&env);
    let client = deploy_on(&env, target, &usdc, &collector, 100);
    let payer = env.register(ProbeAccount, ());
    let recipient = Address::generate(&env);
    StellarAssetClient::new(&env, &usdc).mint(&payer, &100_0000000);
    let token = TokenClient::new(&env, &usdc);
    env.set_auths(&[]);
    Account {
        env,
        client,
        usdc,
        token,
        payer,
        recipient,
        collector,
    }
}

impl Account<'_> {
    fn sign(&self, auth_nonce: i64, contract: &Address, amount: i128, nonce: u64) {
        self.env.set_auths(&[entry::pay_entry(
            &self.env,
            auth_nonce,
            contract,
            &self.usdc,
            &self.collector,
            &self.payer,
            &self.recipient,
            amount,
            nonce,
        )]);
    }
}

#[test]
fn payer_account_contract_cannot_reenter_during_check_auth() {
    for target in TARGETS {
        let a = account_setup(target);
        let account = ProbeAccountClient::new(&a.env, &a.payer);
        let again: SVec<Val> = (&a.payer, &a.recipient, 10_0000000i128, 2u64).into_val(&a.env);
        account.arm(&a.client.address, &Symbol::new(&a.env, "pay"), &again);
        a.sign(1, &a.client.address, 10_0000000, 1);
        assert_eq!(
            a.client.pay(&a.payer, &a.recipient, &10_0000000, &1),
            1000000
        );
        // `__check_auth` a bien tourné et son rappel a été refusé par l'hôte.
        assert_eq!(
            account.errors(),
            soroban_sdk::vec![&a.env, reentry_error()],
            "{target:?}"
        );
        assert_eq!(a.client.last_nonce(&a.payer), 1);
        assert_eq!(a.token.balance(&a.recipient), 9_9000000);
        assert_eq!(a.token.balance(&a.payer), 90_0000000);
    }
}

// ---------------------------------------------------------------------------
// Débordement d'entier
// ---------------------------------------------------------------------------

struct Rich<'a> {
    env: Env,
    client: TapToPayClient<'a>,
    token: TokenClient<'a>,
    payer: Address,
    recipient: Address,
    collector: Address,
}

/// Payeur détenant `i128::MAX` unités : un échec ne peut donc pas venir d'un
/// solde insuffisant.
fn rich_setup<'a>(target: Target, bps: u32) -> Rich<'a> {
    let env = Env::default();
    env.mock_all_auths();
    let usdc = new_sac(&env);
    let collector = Address::generate(&env);
    let client = deploy_on(&env, target, &usdc, &collector, bps);
    let payer = Address::generate(&env);
    let recipient = Address::generate(&env);
    StellarAssetClient::new(&env, &usdc).mint(&payer, &i128::MAX);
    let token = TokenClient::new(&env, &usdc);
    Rich {
        env,
        client,
        token,
        payer,
        recipient,
        collector,
    }
}

/// Le paiement doit être refusé par `ArithmeticOverflow`, sans effet.
fn assert_overflow_trap(r: &Rich, target: Target, amount: i128, nonce: u64) {
    assert_eq!(
        r.client.try_pay(&r.payer, &r.recipient, &amount, &nonce),
        Err(Ok(Error::ArithmeticOverflow)),
        "{target:?} {amount}"
    );
    assert_eq!(r.env.events().all().events().len(), 0);
    assert_eq!(r.client.last_nonce(&r.payer), 0);
    assert_eq!(r.token.balance(&r.payer), i128::MAX);
    assert_eq!(r.token.balance(&r.recipient), 0);
    assert_eq!(r.token.balance(&r.collector), 0);
}

#[test]
fn amount_i128_max_traps_without_consuming_the_nonce() {
    for target in TARGETS {
        for bps in [MIN_FEE_BPS, MAX_FEE_BPS] {
            let r = rich_setup(target, bps);
            assert_overflow_trap(&r, target, i128::MAX, 1);
            // Le même nonce reste utilisable pour un paiement valide.
            r.client.pay(&r.payer, &r.recipient, &10_0000000, &1);
            assert_eq!(r.client.last_nonce(&r.payer), 1);
        }
    }
}

#[test]
fn overflow_boundary_is_exact_on_both_sides() {
    for target in TARGETS {
        for bps in [MIN_FEE_BPS, 80, MAX_FEE_BPS] {
            let r = rich_setup(target, bps);
            // Plus grand montant dont `amount * bps` tient dans un i128.
            let largest = i128::MAX / bps as i128;
            assert_overflow_trap(&r, target, largest + 1, 1);
            let fee = r.client.pay(&r.payer, &r.recipient, &largest, &1);
            // Quotient et reste séparés : aucun débordement dans l'attendu.
            let expected = largest / 10_000 * bps as i128 + largest % 10_000 * bps as i128 / 10_000;
            assert_eq!(fee, expected, "{target:?} {bps}");
            assert_eq!(r.token.balance(&r.collector), fee);
            assert_eq!(r.token.balance(&r.recipient), largest - fee);
            assert_eq!(r.token.balance(&r.payer), i128::MAX - largest);
        }
    }
}

#[test]
fn extreme_negative_amounts_are_rejected_without_consuming_the_nonce() {
    for target in TARGETS {
        let r = rich_setup(target, 100);
        for amount in [i128::MIN, i128::MIN + 1, -1, 0] {
            assert_eq!(
                r.client.try_pay(&r.payer, &r.recipient, &amount, &1),
                Err(Ok(Error::InvalidAmount)),
                "{target:?} {amount}"
            );
        }
        assert_eq!(r.client.last_nonce(&r.payer), 0);
        assert_eq!(r.token.balance(&r.payer), i128::MAX);
    }
}

// ---------------------------------------------------------------------------
// Rejeu
// ---------------------------------------------------------------------------

#[test]
fn consumed_nonce_is_rejected_even_with_other_recipient_or_amount() {
    for target in TARGETS {
        let r = rich_setup(target, 100);
        r.client.pay(&r.payer, &r.recipient, &10_0000000, &7);
        let other = Address::generate(&r.env);
        for (to, amount) in [
            (&r.recipient, 10_0000000i128),
            (&other, 10_0000000),
            (&r.recipient, 1),
            (&other, 99),
        ] {
            assert_eq!(
                r.client.try_pay(&r.payer, to, &amount, &7),
                Err(Ok(Error::InvalidNonce)),
                "{target:?}"
            );
        }
        assert_eq!(r.token.balance(&r.payer), i128::MAX - 10_0000000);
        assert_eq!(r.token.balance(&other), 0);
    }
}

#[test]
fn failed_payment_can_be_retried_once_and_only_once() {
    for target in TARGETS {
        let env = Env::default();
        env.mock_all_auths();
        let usdc = new_sac(&env);
        let client = deploy_on(&env, target, &usdc, &Address::generate(&env), 100);
        let (payer, recipient) = (Address::generate(&env), Address::generate(&env));
        // Solde insuffisant (erreur 10 du contrat d'actif) : nonce intact.
        assert_eq!(
            client.try_pay(&payer, &recipient, &10_0000000, &7),
            Err(Err(soroban_sdk::InvokeError::Contract(10)))
        );
        assert_eq!(client.last_nonce(&payer), 0);
        StellarAssetClient::new(&env, &usdc).mint(&payer, &100_0000000);
        client.pay(&payer, &recipient, &10_0000000, &7);
        assert_eq!(
            client.try_pay(&payer, &recipient, &10_0000000, &7),
            Err(Ok(Error::InvalidNonce)),
            "{target:?}"
        );
        assert_eq!(TokenClient::new(&env, &usdc).balance(&payer), 90_0000000);
    }
}

/// Deux barrières indépendantes : le nonce d'autorisation de l'hôte (une
/// signature ne sert qu'une fois) puis le nonce de paiement du contrat (même
/// avec une signature neuve).
#[test]
fn replayed_authorization_and_resigned_payment_are_both_rejected() {
    for target in TARGETS {
        let a = account_setup(target);
        a.sign(41, &a.client.address, 10_0000000, 1);
        a.client.pay(&a.payer, &a.recipient, &10_0000000, &1);
        // 1. La même entrée d'autorisation, rejouée à l'identique.
        a.sign(41, &a.client.address, 10_0000000, 1);
        let msg = host_error(|| a.client.pay(&a.payer, &a.recipient, &10_0000000, &1));
        assert!(
            msg.starts_with("HostError: Error(Auth, ExistingValue)"),
            "{target:?} : {}",
            msg.lines().next().unwrap_or("")
        );
        // 2. Une autorisation neuve sur le nonce de paiement déjà consommé.
        a.sign(42, &a.client.address, 10_0000000, 1);
        assert_eq!(
            a.client.try_pay(&a.payer, &a.recipient, &10_0000000, &1),
            Err(Ok(Error::InvalidNonce)),
            "{target:?}"
        );
        assert_eq!(a.token.balance(&a.payer), 90_0000000);
        assert_eq!(a.token.balance(&a.recipient), 9_9000000);
    }
}

#[test]
fn authorization_for_one_instance_is_refused_by_another() {
    for target in TARGETS {
        let a = account_setup(target);
        a.env.mock_all_auths();
        let second = deploy_on(&a.env, target, &a.usdc, &a.collector, 100);
        // Signé pour la première instance, présenté à la seconde.
        a.sign(7, &a.client.address, 10_0000000, 1);
        assert_auth_refused(|| second.pay(&a.payer, &a.recipient, &10_0000000, &1));
        assert_eq!(second.last_nonce(&a.payer), 0);
        assert_eq!(a.token.balance(&a.payer), 100_0000000);
        // Témoin : le même paiement signé pour la seconde instance passe.
        a.sign(8, &second.address, 10_0000000, 1);
        assert_eq!(second.pay(&a.payer, &a.recipient, &10_0000000, &1), 1000000);
    }
}

/// Le nonce vit en stockage persistant (90 jours). Une fois ce délai dépassé,
/// l'entrée est archivée, pas effacée : l'ancien nonce reste refusé.
#[test]
fn consumed_nonce_is_still_rejected_after_its_ttl_has_expired() {
    for target in TARGETS {
        let r = rich_setup(target, 100);
        r.client.pay(&r.payer, &r.recipient, &10_0000000, &5);
        r.env
            .ledger()
            .with_mut(|l| l.sequence_number += NONCE_TTL + DAY_IN_LEDGERS);
        assert_eq!(
            r.client.try_pay(&r.payer, &r.recipient, &10_0000000, &5),
            Err(Ok(Error::InvalidNonce)),
            "{target:?}"
        );
        assert_eq!(r.client.last_nonce(&r.payer), 5);
        assert_eq!(r.token.balance(&r.recipient), 9_9000000);
    }
}
