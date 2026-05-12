# PFFT GPU Miner ⛏️🎮

Rust + OpenCL miner for **PFFT (Pow Free Fair Token)** on Ethereum mainnet.
Ported from the battle-tested HASH256 Rust miner — same keccak256 PoW, same multi-GPU pattern.

Contract: [`0xEFAd2Eab7172dDEbE5Ce7a41f5Ddf8fCcE4Ca0CB`](https://etherscan.io/address/0xEFAd2Eab7172dDEbE5Ce7a41f5Ddf8fCcE4Ca0CB)

## Why this fork?

The reference repo ships a single-threaded Python miner that hits ~175k H/s — at 28-bit PoW difficulty that's one mint every ~25 minutes. This fork uses the proven Rust/OpenCL kernel from the HASH256 miner, giving you:

| Backend | Hashrate (est.) | Time per mint (28-bit) |
|---------|-----------------|------------------------|
| Python (reference) | ~175 KH/s | ~25 min |
| Rust CPU (8 cores) | ~5-10 MH/s | ~30-60 sec |
| 1x RTX 4090 (OpenCL) | ~300 MH/s | ~1 sec |
| 4x 4060 Ti (CUDA_VISIBLE_DEVICES) | ~120 MH/s each | <1 sec |

At wallet cap (10,000 PFFT ≈ 35 mints) you're done in roughly a minute on a 4090.

## Requirements

- Rust toolchain ≥ 1.75 — install via [rustup.rs](https://rustup.rs)
- For GPU: NVIDIA/AMD OpenCL runtime (comes with the CUDA toolkit or AMD ROCm)
- Ethereum wallet with ETH for gas (~0.00005 ETH per mint)

## Build

```bash
# GPU build (default feature)
cargo build --release

# CPU-only build
cargo build --release --no-default-features
```

Binary lands at `target/release/pfft-miner-rs`.

## Run

### Quick start

```bash
cp .env.example .env
# edit .env, set PRIVATE_KEY=0x...
cargo run --release
```

### Env vars

| Variable | Default | Description |
|----------|---------|-------------|
| `PRIVATE_KEY` | — | EVM private key (required) |
| `RPC_URL` | `https://ethereum-rpc.publicnode.com` | Ethereum RPC |
| `GPU` | unset | Set to `1` to enable OpenCL backend |
| `GPU_BATCH` | `4194304` | Nonces per kernel dispatch |
| `MINER_THREADS` | `num_cpus` | CPU worker threads (when GPU off) |
| `PRIORITY_GWEI` | `2` | EIP-1559 priority tip |
| `MAX_FEE_GWEI` | `30` | EIP-1559 max fee ceiling |

### Multi-GPU (e.g. 4x 4060 Ti)

OpenCL's `Device::first()` only picks GPU 0, so run one process per GPU:

```bash
for i in 0 1 2 3; do
  CUDA_VISIBLE_DEVICES=$i GPU=1 \
    nohup ./target/release/pfft-miner-rs > miner-gpu$i.log 2>&1 &
done
```

Each process uses the same wallet (same key) — the contract challenge is per-wallet, so all 4 GPUs race the same nonce. First to find + submit wins; the others' attempts get discarded. That's fine: wall-clock time is what matters and 4x parallel random-start is still faster than 1x.

## Vast.ai setup (one-liner)

On a rented box (Ubuntu 22.04 + CUDA 12.x image):

```bash
# 1. Install Rust + OpenCL headers
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
source $HOME/.cargo/env
apt-get update && apt-get install -y ocl-icd-opencl-dev

# 2. Clone & build
git clone https://github.com/adul69/pfft-gpu-miner && cd pfft-gpu-miner
cargo build --release

# 3. Run
PRIVATE_KEY=0xYOUR_BURNER_KEY GPU=1 ./target/release/pfft-miner-rs
```

## How it works

1. Read per-wallet PoW challenge from `currentPowChallenge(miner)`
2. Brute force `keccak256(challenge || nonce) <= target` where target = `(2^256 - 1) >> (hexZeros * 4)`
3. Verify nonce on-chain via `isValidPow(miner, nonce)` **before** spending gas
4. Submit `freeMint(nonce)` with EIP-1559 gas
5. Repeat until wallet cap (10k PFFT) or max supply (21M) is reached

The watchdog task polls `currentPowHexZeros` every 20s. If difficulty bumps mid-round, the round restarts on the new target.

## Economics (May 2026 snapshot)

- Supply: ~31% minted, PoW difficulty 28-bit (7 hex zeros)
- Price: ~$0.0019, liquidity ~$3.5k (micro-cap)
- Per mint: ~284 PFFT ≈ **$0.54**, gas ≈ $0.12
- Wallet cap value: 10k PFFT ≈ **$19** at current price

**Reality check**: with $3.5k liquidity, dumping 10k PFFT will eat most of the pool. Don't expect to actually realize $19 per wallet — slippage is brutal at this size.

## Security

- `wallet.json` / `.env` are gitignored
- Use a **burner** key — this is a micro-cap token farmed by whoever finds it
- Private-key exposure risk: don't paste your main wallet here

## License

MIT — you take the risk.

## Credits

- Reference Python miner: [`deniginsb/pfft-miner`](https://github.com/deniginsb/pfft-miner)
- OpenCL kernel + Rust harness: [`mrfunntastiic/hash256-cli-with-gpu`](https://github.com/mrfunntastiic/hash256-cli-with-gpu)
