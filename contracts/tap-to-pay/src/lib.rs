#![no_std]
//! Tap-to-Pay : paiement en USDC avec frais, administré (collecteur modifiable, pause, admin en deux temps).

use soroban_sdk::{
    contract, contracterror, contractevent, contractimpl, contracttype, token, Address, Env,
    Executable,
};

const BPS_DENOMINATOR: i128 = 10_000;
pub const MIN_FEE_BPS: u32 = 75;
pub const MAX_FEE_BPS: u32 = 100;
const DAY_IN_LEDGERS: u32 = 17_280;
const NONCE_TTL: u32 = 90 * DAY_IN_LEDGERS;
const NONCE_TTL_THRESHOLD: u32 = NONCE_TTL - DAY_IN_LEDGERS;
pub const MAX_NONCE_AHEAD_MS: u64 = 60 * 60 * 1000;
const INSTANCE_TTL: u32 = 90 * DAY_IN_LEDGERS;
const INSTANCE_TTL_THRESHOLD: u32 = INSTANCE_TTL - DAY_IN_LEDGERS;

#[contracterror]
#[derive(Copy, Clone, Debug, Eq, PartialEq, PartialOrd, Ord)]
#[repr(u32)]
pub enum Error {
    // 1 (AlreadyInitialized) retiré avec `initialize` : code non réutilisé.
    NotInitialized = 2,
    InvalidAmount = 3,
    SamePartyPayment = 4,
    InvalidNonce = 5,
    InvalidFee = 6,
    InvalidRecipient = 7,
    // Nouveaux codes hors de la plage du contrat d'actif Stellar (1 à 15).
    InvalidToken = 101,
    InvalidFeeCollector = 102,
    InvalidAdmin = 103,
    NoPendingAdmin = 104,
    Paused = 105,
    ArithmeticOverflow = 106,
}

#[contracttype]
#[derive(Clone)]
pub enum DataKey {
    Admin,
    Usdc,
    FeeCollector,
    FeeBps,
    Nonce(Address),
    PendingAdmin,
    Paused,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Config {
    pub admin: Address,
    pub token: Address,
    pub fee_collector: Address,
    pub fee_bps: u32,
    pub paused: bool,
    pub pending_admin: Option<Address>,
}

/// Inchangé : le décodage du backend reste valable.
#[contractevent(topics = ["payment"])]
pub struct Payment {
    #[topic]
    pub payer: Address,
    #[topic]
    pub recipient: Address,
    pub amount: i128,
    pub fee: i128,
    pub nonce: u64,
}

#[contractevent(topics = ["configured"])]
pub struct Configured {
    #[topic]
    pub admin: Address,
    pub token: Address,
    pub fee_collector: Address,
    pub fee_bps: u32,
}

#[contractevent(topics = ["fee_changed"])]
pub struct FeeChanged {
    pub old_fee_bps: u32,
    pub new_fee_bps: u32,
}

#[contractevent(topics = ["collector_set"])]
pub struct CollectorChanged {
    pub old_collector: Address,
    pub new_collector: Address,
}

#[contractevent(topics = ["admin_proposed"])]
pub struct AdminProposed {
    pub admin: Address,
    pub proposed: Address,
}

#[contractevent(topics = ["admin_changed"])]
pub struct AdminChanged {
    pub old_admin: Address,
    pub new_admin: Address,
}

#[contractevent(topics = ["pause_changed"])]
pub struct PauseChanged {
    pub paused: bool,
}

fn extend_instance_ttl(env: &Env) {
    env.storage()
        .instance()
        .extend_ttl(INSTANCE_TTL_THRESHOLD, INSTANCE_TTL);
}

fn check_fee_bps(fee_bps: u32) -> Result<(), Error> {
    if (MIN_FEE_BPS..=MAX_FEE_BPS).contains(&fee_bps) {
        Ok(())
    } else {
        Err(Error::InvalidFee)
    }
}

/// Le jeton doit être un contrat d'actif Stellar (protocole 23+). Ne prouve PAS que c'est l'USDC.
fn check_token(token: &Address) -> Result<(), Error> {
    match token.executable() {
        Some(Executable::StellarAsset) => Ok(()),
        _ => Err(Error::InvalidToken),
    }
}

/// Le collecteur n'est ni le contrat ni le jeton et peut recevoir : pour un compte G,
/// `authorized` échoue sans ligne de confiance et rend `false` si elle est gelée.
fn check_collector(env: &Env, token: &Address, collector: &Address) -> Result<(), Error> {
    if *collector == env.current_contract_address() || collector == token {
        return Err(Error::InvalidFeeCollector);
    }
    match token::StellarAssetClient::new(env, token).try_authorized(collector) {
        Ok(Ok(true)) => Ok(()),
        _ => Err(Error::InvalidFeeCollector),
    }
}

fn require_admin(env: &Env) -> Result<Address, Error> {
    let admin: Address = env
        .storage()
        .instance()
        .get(&DataKey::Admin)
        .ok_or(Error::NotInitialized)?;
    admin.require_auth();
    Ok(admin)
}

#[contract]
pub struct TapToPay;

#[contractimpl]
impl TapToPay {
    pub fn __constructor(
        env: Env,
        admin: Address,
        usdc: Address,
        fee_collector: Address,
        fee_bps: u32,
    ) -> Result<(), Error> {
        admin.require_auth();
        if admin == env.current_contract_address() {
            return Err(Error::InvalidAdmin);
        }
        check_fee_bps(fee_bps)?;
        check_token(&usdc)?;
        check_collector(&env, &usdc, &fee_collector)?;
        let s = env.storage().instance();
        s.set(&DataKey::Admin, &admin);
        s.set(&DataKey::Usdc, &usdc);
        s.set(&DataKey::FeeCollector, &fee_collector);
        s.set(&DataKey::FeeBps, &fee_bps);
        extend_instance_ttl(&env);
        Configured {
            admin,
            token: usdc,
            fee_collector,
            fee_bps,
        }
        .publish(&env);
        Ok(())
    }

    pub fn pay(
        env: Env,
        payer: Address,
        recipient: Address,
        amount: i128,
        nonce: u64,
    ) -> Result<i128, Error> {
        payer.require_auth();
        if amount <= 0 {
            return Err(Error::InvalidAmount);
        }
        if payer == recipient {
            return Err(Error::SamePartyPayment);
        }
        if recipient == env.current_contract_address() {
            return Err(Error::InvalidRecipient);
        }
        let s = env.storage().instance();
        let usdc: Address = s.get(&DataKey::Usdc).ok_or(Error::NotInitialized)?;
        let collector: Address = s.get(&DataKey::FeeCollector).ok_or(Error::NotInitialized)?;
        let bps: u32 = s.get(&DataKey::FeeBps).ok_or(Error::NotInitialized)?;
        if s.get(&DataKey::Paused).unwrap_or(false) {
            return Err(Error::Paused);
        }
        if recipient == usdc {
            return Err(Error::InvalidRecipient);
        }
        extend_instance_ttl(&env);

        let key = DataKey::Nonce(payer.clone());
        let last: u64 = env.storage().persistent().get(&key).unwrap_or(0);
        let ceiling = env
            .ledger()
            .timestamp()
            .saturating_mul(1000)
            .saturating_add(MAX_NONCE_AHEAD_MS);
        if nonce <= last || nonce > ceiling {
            return Err(Error::InvalidNonce);
        }
        env.storage().persistent().set(&key, &nonce);
        env.storage()
            .persistent()
            .extend_ttl(&key, NONCE_TTL_THRESHOLD, NONCE_TTL);

        let fee = amount
            .checked_mul(i128::from(bps))
            .and_then(|v| v.checked_div(BPS_DENOMINATOR))
            .ok_or(Error::ArithmeticOverflow)?;
        let net = amount.checked_sub(fee).ok_or(Error::ArithmeticOverflow)?;
        let token = token::Client::new(&env, &usdc);
        token.transfer(&payer, &recipient, &net);
        if fee > 0 {
            token.transfer(&payer, &collector, &fee);
        }
        Payment {
            payer,
            recipient,
            amount,
            fee,
            nonce,
        }
        .publish(&env);
        Ok(fee)
    }

    pub fn set_fee_bps(env: Env, fee_bps: u32) -> Result<(), Error> {
        require_admin(&env)?;
        check_fee_bps(fee_bps)?;
        let s = env.storage().instance();
        let old: u32 = s.get(&DataKey::FeeBps).ok_or(Error::NotInitialized)?;
        s.set(&DataKey::FeeBps, &fee_bps);
        extend_instance_ttl(&env);
        FeeChanged {
            old_fee_bps: old,
            new_fee_bps: fee_bps,
        }
        .publish(&env);
        Ok(())
    }

    pub fn set_fee_collector(env: Env, fee_collector: Address) -> Result<(), Error> {
        require_admin(&env)?;
        let s = env.storage().instance();
        let usdc: Address = s.get(&DataKey::Usdc).ok_or(Error::NotInitialized)?;
        let old: Address = s.get(&DataKey::FeeCollector).ok_or(Error::NotInitialized)?;
        check_collector(&env, &usdc, &fee_collector)?;
        s.set(&DataKey::FeeCollector, &fee_collector);
        extend_instance_ttl(&env);
        CollectorChanged {
            old_collector: old,
            new_collector: fee_collector,
        }
        .publish(&env);
        Ok(())
    }

    pub fn propose_admin(env: Env, new_admin: Address) -> Result<(), Error> {
        let admin = require_admin(&env)?;
        if new_admin == env.current_contract_address() {
            return Err(Error::InvalidAdmin);
        }
        env.storage()
            .instance()
            .set(&DataKey::PendingAdmin, &new_admin);
        extend_instance_ttl(&env);
        AdminProposed {
            admin,
            proposed: new_admin,
        }
        .publish(&env);
        Ok(())
    }

    pub fn accept_admin(env: Env) -> Result<(), Error> {
        let s = env.storage().instance();
        let pending: Address = s.get(&DataKey::PendingAdmin).ok_or(Error::NoPendingAdmin)?;
        pending.require_auth();
        let old: Address = s.get(&DataKey::Admin).ok_or(Error::NotInitialized)?;
        s.set(&DataKey::Admin, &pending);
        s.remove(&DataKey::PendingAdmin);
        extend_instance_ttl(&env);
        AdminChanged {
            old_admin: old,
            new_admin: pending,
        }
        .publish(&env);
        Ok(())
    }

    pub fn set_paused(env: Env, paused: bool) -> Result<(), Error> {
        require_admin(&env)?;
        env.storage().instance().set(&DataKey::Paused, &paused);
        extend_instance_ttl(&env);
        PauseChanged { paused }.publish(&env);
        Ok(())
    }

    pub fn config(env: Env) -> Result<Config, Error> {
        let s = env.storage().instance();
        Ok(Config {
            admin: s.get(&DataKey::Admin).ok_or(Error::NotInitialized)?,
            token: s.get(&DataKey::Usdc).ok_or(Error::NotInitialized)?,
            fee_collector: s.get(&DataKey::FeeCollector).ok_or(Error::NotInitialized)?,
            fee_bps: s.get(&DataKey::FeeBps).ok_or(Error::NotInitialized)?,
            paused: s.get(&DataKey::Paused).unwrap_or(false),
            pending_admin: s.get(&DataKey::PendingAdmin),
        })
    }

    pub fn fee_bps(env: Env) -> Result<u32, Error> {
        env.storage()
            .instance()
            .get(&DataKey::FeeBps)
            .ok_or(Error::NotInitialized)
    }

    pub fn last_nonce(env: Env, payer: Address) -> u64 {
        env.storage()
            .persistent()
            .get(&DataKey::Nonce(payer))
            .unwrap_or(0)
    }
}

// Les montants des tests suivent les 7 décimales de l’actif (`10_0000000` = 10).
#[cfg(test)]
#[allow(clippy::inconsistent_digit_grouping)]
mod test;
#[cfg(test)]
#[allow(clippy::inconsistent_digit_grouping)]
mod test_admin;
