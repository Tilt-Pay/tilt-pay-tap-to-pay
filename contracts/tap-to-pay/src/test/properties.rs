//! Propriétés sur des valeurs tirées au hasard : partage des frais, débordement, nonce.
//!
//! Générateur SplitMix64 à graine fixe, sans dépendance : les mêmes cas sont
//! rejoués à chaque exécution. Chaque message d'échec donne la graine et le cas.
//! Les scénarios tournent sur le code source (`Native`) et sur le wasm
//! candidat (`Wasm`). Hôte local, autorisations simulées.

extern crate std;

use super::*;
use soroban_sdk::{
    testutils::EnvTestConfig,
    token::{StellarAssetClient, TokenClient},
    Event as _,
};

const WASM: &[u8] = include_bytes!("../../test_fixtures/tap_to_pay.candidate.wasm");
const SEEDS: [u64; 4] = [1, 0xDEAD_BEEF, 0x0123_4567_89AB_CDEF, u64::MAX];

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Entier dans `0..n` (`n > 0`).
    fn below(&mut self, n: u128) -> u128 {
        ((u128::from(self.next()) << 64) | u128::from(self.next())) % n
    }

    fn bps(&mut self) -> u32 {
        MIN_FEE_BPS + self.below(u128::from(MAX_FEE_BPS - MIN_FEE_BPS + 1)) as u32
    }

    /// Montant dans `1..=max`, réparti sur tous les ordres de grandeur, avec
    /// une part de valeurs proches des paliers d'arrondi et des bornes.
    fn amount(&mut self, bps: u32, max: i128) -> i128 {
        let raw = match self.below(8) {
            // Juste autour du montant où le frais passe à `k` unités.
            0 | 1 => {
                let k = 1 + self.below(1_000_000) as i128;
                let step = (k * 10_000 + i128::from(bps) - 1) / i128::from(bps);
                step + self.below(5) as i128 - 2
            }
            // Près du plus grand montant accepté.
            2 => max - self.below(1_000) as i128,
            _ => {
                let bits = 1 + self.below(127) as u32;
                self.below(1u128 << bits) as i128
            }
        };
        raw.clamp(1, max)
    }
}

struct World<'a> {
    env: Env,
    client: TapToPayClient<'a>,
    token: TokenClient<'a>,
    mint: StellarAssetClient<'a>,
    collector: Address,
}

fn world<'a>(wasm: bool) -> World<'a> {
    // Pas d'instantané : des centaines d'appels par environnement.
    let env = Env::new_with_config(EnvTestConfig {
        capture_snapshot_at_drop: false,
    });
    env.mock_all_auths_allowing_non_root_auth();
    let usdc = env
        .register_stellar_asset_contract_v2(Address::generate(&env))
        .address();
    let admin = Address::generate(&env);
    let collector = Address::generate(&env);
    let args = (&admin, &usdc, &collector, MAX_FEE_BPS);
    let id = if wasm {
        env.register(WASM, args)
    } else {
        env.register(TapToPay, args)
    };
    World {
        client: TapToPayClient::new(&env, &id),
        token: TokenClient::new(&env, &usdc),
        mint: StellarAssetClient::new(&env, &usdc),
        env,
        collector,
    }
}

/// (sur le wasm ?, nombre de cas par graine). Le wasm est plus lent.
const RUNS: [(bool, u32); 2] = [(false, 250), (true, 50)];

#[test]
fn random_payments_split_exactly_and_conserve_funds() {
    for (wasm, cases) in RUNS {
        for seed in SEEDS {
            let w = world(wasm);
            let mut rng = Rng(seed);
            let payer = Address::generate(&w.env);
            let mut collected = 0i128;
            for case in 0..cases {
                let bps = rng.bps();
                let amount = rng.amount(bps, i128::MAX / i128::from(bps));
                let ctx =
                    std::format!("wasm={wasm} graine={seed} cas={case} montant={amount} bps={bps}");
                let recipient = Address::generate(&w.env);
                w.client.set_fee_bps(&bps);
                w.mint.mint(&payer, &amount);
                let nonce = u64::from(case) + 1;
                let fee = w.client.pay(&payer, &recipient, &amount, &nonce);
                // À lire avant tout autre appel : seuls les événements du
                // dernier appel sont conservés.
                let events = w.env.events().all().filter_by_contract(&w.client.address);
                assert_eq!(
                    events,
                    [Payment {
                        payer: payer.clone(),
                        recipient: recipient.clone(),
                        amount,
                        fee,
                        nonce,
                    }
                    .to_xdr(&w.env, &w.client.address)],
                    "{ctx}"
                );
                // Quotient et reste séparés : calcul indépendant de celui du contrat.
                let b = i128::from(bps);
                let expected = amount / 10_000 * b + amount % 10_000 * b / 10_000;
                assert_eq!(fee, expected, "{ctx}");
                assert!(fee >= 0 && fee <= amount / 100, "{ctx} frais={fee}");
                collected += fee;
                assert_eq!(w.token.balance(&recipient), amount - fee, "{ctx}");
                assert_eq!(w.token.balance(&w.collector), collected, "{ctx}");
                assert_eq!(w.token.balance(&payer), 0, "{ctx}");
                assert_eq!(w.token.balance(&w.client.address), 0, "{ctx}");
            }
        }
    }
}

#[test]
fn random_amounts_beyond_the_overflow_bound_have_no_effect() {
    for (wasm, cases) in RUNS {
        for seed in SEEDS {
            let w = world(wasm);
            let mut rng = Rng(seed);
            let (payer, recipient) = (Address::generate(&w.env), Address::generate(&w.env));
            w.mint.mint(&payer, &i128::MAX);
            for case in 0..cases {
                let bps = rng.bps();
                let largest = i128::MAX / i128::from(bps);
                let amount = largest + 1 + rng.below((i128::MAX - largest) as u128) as i128;
                let ctx =
                    std::format!("wasm={wasm} graine={seed} cas={case} montant={amount} bps={bps}");
                w.client.set_fee_bps(&bps);
                assert_eq!(
                    w.client.try_pay(&payer, &recipient, &amount, &1),
                    Err(Ok(Error::ArithmeticOverflow)),
                    "{ctx}"
                );
                assert_eq!(w.client.last_nonce(&payer), 0, "{ctx}");
                assert_eq!(w.token.balance(&payer), i128::MAX, "{ctx}");
            }
        }
    }
}

#[test]
fn random_nonce_sequences_follow_the_rule() {
    for (wasm, cases) in RUNS {
        for seed in SEEDS {
            let w = world(wasm);
            let mut rng = Rng(seed);
            let (payer, recipient) = (Address::generate(&w.env), Address::generate(&w.env));
            w.mint.mint(&payer, &(i128::from(cases) * 100));
            let (mut last, mut accepted, mut now_s) = (0u64, 0i128, 1_800_000_000u64);
            for case in 0..cases {
                now_s += rng.below(3) as u64;
                w.env.ledger().with_mut(|l| l.timestamp = now_s);
                let ceiling = now_s * 1000 + MAX_NONCE_AHEAD_MS;
                // Autour du dernier nonce, autour du plafond, ou quelconque.
                let nonce = match rng.below(4) {
                    0 => last.saturating_add(rng.below(5) as u64).saturating_sub(2),
                    1 => ceiling + rng.below(5) as u64 - 2,
                    2 => now_s * 1000 + rng.below(1_000) as u64,
                    _ => rng.next(),
                };
                let ctx = std::format!(
                    "wasm={wasm} graine={seed} cas={case} nonce={nonce} dernier={last}"
                );
                let result = w.client.try_pay(&payer, &recipient, &100, &nonce);
                if nonce > last && nonce <= ceiling {
                    assert_eq!(result, Ok(Ok(1)), "{ctx}");
                    last = nonce;
                    accepted += 1;
                } else {
                    assert_eq!(result, Err(Ok(Error::InvalidNonce)), "{ctx}");
                }
                assert_eq!(w.client.last_nonce(&payer), last, "{ctx}");
                assert_eq!(w.token.balance(&recipient), accepted * 99, "{ctx}");
            }
            assert!(
                accepted > 0,
                "wasm={wasm} graine={seed} : aucun cas accepté"
            );
        }
    }
}
