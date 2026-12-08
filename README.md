# Tilt Pay: `tap-to-pay` Soroban contract

USDC contactless payment settlement on Stellar, with a bounded fee (0.75 % to 1 %), a pause switch, fee collector
rotation and a two-step admin handover. Built with `soroban-sdk` 30.

**Status:** not externally audited. Deployed on testnet, not on mainnet.

This repository is a source copy of commit `c3294102a047356e69f81e05d5b5618689689b89` of the project's development
repository (contract and tests only, without history).

| Item | Value |
| --- | --- |
| Contract source | `contracts/tap-to-pay/src/lib.rs` |
| Candidate wasm SHA-256 | `07b9de9b88be4921a8d0de635de29488dce464f2479d9d2ec1c903d1d4ecb234` |
| Testnet instance (testnet USDC) | `CBMRGGTUOSPJ7AJSB4VAU5KE66RG3GA4GPORQXMXCEEJJ64WT5Y75GGB` |

## Test

```bash
cargo test
```

Code comments are in French.
