use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use alloy::network::EthereumWallet;
use alloy::primitives::{address, keccak256, Address, B256, U256};
use alloy::providers::{Provider, ProviderBuilder};
use alloy::signers::local::PrivateKeySigner;
use alloy::sol;
use eyre::{eyre, Result};
use rand::Rng;

#[cfg(feature = "gpu")]
mod gpu;

// -----------------------------------------------------------------------------
// PFFT (Pow Free Fair Token) — Ethereum Mainnet
// Contract: https://etherscan.io/address/0xEFAd2Eab7172dDEbE5Ce7a41f5Ddf8fCcE4Ca0CB
// -----------------------------------------------------------------------------
const PFFT_CONTRACT_ADDRESS: Address = address!("EFAd2Eab7172dDEbE5Ce7a41f5Ddf8fCcE4Ca0CB");
const DEFAULT_RPC_URL: &str = "https://ethereum-rpc.publicnode.com";
const CHAIN_ID: u64 = 1;
const CHALLENGE_POLL_INTERVAL: Duration = Duration::from_secs(20);
const STATS_INTERVAL: Duration = Duration::from_secs(2);
const WALLET_CAP_WEI: u128 = 10_000u128 * 1_000_000_000_000_000_000u128; // 10k PFFT

sol! {
    #[sol(rpc)]
    contract PfftToken {
        function currentPowHexZeros() external view returns (uint256);
        function totalMinted() external view returns (uint256);
        function MAX_SUPPLY() external view returns (uint256);
        function calculateActualMint(uint256 requested) external view returns (uint256);
        function currentPowChallenge(address user) external view returns (bytes32);
        function isValidPow(address user, uint256 powNonce) external view returns (bool);
        function mintedByAddress(address user) external view returns (uint256);
        function balanceOf(address account) external view returns (uint256);

        // Mint entry-point: contract re-verifies PoW on-chain.
        function freeMint(uint256 powNonce) external;
    }
}

struct Solution {
    nonce: U256,
}

#[inline]
fn check_proof(challenge: &B256, nonce: U256, target: U256) -> bool {
    // Contract formula: keccak256(abi.encodePacked(challenge, nonce)) <= target
    // bytes32 || uint256 packs to exactly 64 bytes (no extra padding).
    let mut buf = [0u8; 64];
    buf[..32].copy_from_slice(challenge.as_slice());
    buf[32..].copy_from_slice(&nonce.to_be_bytes::<32>());
    let hash = keccak256(buf);
    U256::from_be_bytes::<32>(hash.0) <= target
}

fn difficulty_target(hex_zeros: U256) -> U256 {
    // target = (2^256 - 1) >> (hex_zeros * 4)
    // U256::MAX shifted right by the required number of leading zero bits.
    let shift = (hex_zeros.saturating_to::<u64>() * 4).min(255) as usize;
    U256::MAX >> shift
}

/// CPU thread pool — each thread iterates nonces with stride = num_threads
/// so no two threads ever hash the same nonce.
fn run_workers(
    challenge: B256,
    target: U256,
    start_nonce: U256,
    stop_flag: Arc<AtomicBool>,
    attempts_counter: Arc<AtomicU64>,
    num_threads: usize,
) -> Option<Solution> {
    let solution_slot: Mutex<Option<Solution>> = Mutex::new(None);
    let stride = U256::from(num_threads);

    std::thread::scope(|s| {
        for tid in 0..num_threads {
            let stop_flag = &stop_flag;
            let attempts_counter = &attempts_counter;
            let solution_slot = &solution_slot;
            s.spawn(move || {
                let mut nonce = start_nonce + U256::from(tid);
                let mut local_attempts: u64 = 0;
                loop {
                    if check_proof(&challenge, nonce, target) {
                        let mut slot = solution_slot.lock().unwrap();
                        if slot.is_none() {
                            *slot = Some(Solution { nonce });
                        }
                        stop_flag.store(true, Ordering::Relaxed);
                        attempts_counter.fetch_add(local_attempts, Ordering::Relaxed);
                        return;
                    }
                    nonce += stride;
                    local_attempts += 1;

                    if local_attempts & 0x3FFF == 0 {
                        attempts_counter.fetch_add(local_attempts, Ordering::Relaxed);
                        local_attempts = 0;
                        if stop_flag.load(Ordering::Relaxed) {
                            return;
                        }
                    }
                }
            });
        }
    });

    solution_slot.into_inner().ok().flatten()
}

fn hex_short(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(16);
    for b in bytes.iter().take(8) {
        s.push_str(&format!("{:02x}", b));
    }
    s
}

#[tokio::main(flavor = "multi_thread")]
async fn main() -> Result<()> {
    let _ = dotenvy::dotenv();

    println!("⛏️  PFFT Miner (Rust, GPU-accelerated)");
    println!("   Contract: {PFFT_CONTRACT_ADDRESS}");
    println!("====================================\n");

    // --- Key loading ---
    let raw_key = match std::env::var("PRIVATE_KEY") {
        Ok(v) => v,
        Err(_) => {
            println!("⚠️  No PRIVATE_KEY env var found.");
            rpassword::prompt_password("Private Key: ")?
        }
    };
    let key_trimmed = raw_key.trim().trim_start_matches("0x");
    if key_trimmed.len() != 64 {
        return Err(eyre!("Invalid private key length (expected 64 hex chars)"));
    }
    let signer: PrivateKeySigner = key_trimmed.parse()?;
    let miner_address = signer.address();
    let wallet = EthereumWallet::from(signer);

    let rpc_url_str = std::env::var("RPC_URL").unwrap_or_else(|_| DEFAULT_RPC_URL.to_string());
    let provider = ProviderBuilder::new()
        .with_recommended_fillers()
        .wallet(wallet)
        .on_http(rpc_url_str.parse()?);

    let contract = PfftToken::new(PFFT_CONTRACT_ADDRESS, provider.clone());

    let num_threads = std::env::var("MINER_THREADS")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or_else(num_cpus::get);

    println!("📍 Wallet: {miner_address}");
    println!("⛽ RPC:    {rpc_url_str}");
    println!("🧵 CPU threads: {num_threads}");

    // --- Initial contract state ---
    let hex_zeros_u256 = contract.currentPowHexZeros().call().await?._0;
    let total_minted = contract.totalMinted().call().await?._0;
    let max_supply = contract.MAX_SUPPLY().call().await?._0;
    let wallet_minted = contract.mintedByAddress(miner_address).call().await?._0;
    let bal_eth = provider.get_balance(miner_address).await?;

    let difficulty_bits = hex_zeros_u256.saturating_to::<u64>() * 4;
    let progress_bp = if max_supply > U256::ZERO {
        (total_minted * U256::from(10_000u64) / max_supply).saturating_to::<u64>()
    } else {
        0
    };

    println!("\n📊 Contract state:");
    println!(
        "   Minted : {} / {} PFFT ({}.{:02}%)",
        total_minted / U256::from(10u128.pow(18)),
        max_supply / U256::from(10u128.pow(18)),
        progress_bp / 100,
        progress_bp % 100
    );
    println!("   PoW    : {hex_zeros_u256} hex zeros ({difficulty_bits}-bit)");
    println!(
        "   You    : {} / 10000 PFFT  |  ETH: {:.6}",
        wallet_minted / U256::from(10u128.pow(18)),
        bal_eth.to::<u128>() as f64 / 1e18
    );

    if total_minted >= max_supply {
        return Err(eyre!("Max supply already reached"));
    }
    if wallet_minted >= U256::from(WALLET_CAP_WEI) {
        return Err(eyre!("Wallet already hit 10k PFFT cap"));
    }
    if bal_eth.to::<u128>() < 50_000_000_000_000u128 {
        eprintln!("⚠️  Low ETH balance — need ~0.00005 ETH minimum for gas");
    }

    // --- Optional GPU backend ---
    let gpu_enabled = std::env::var("GPU").ok().as_deref() == Some("1");
    #[cfg(feature = "gpu")]
    let gpu_miner: Option<Arc<gpu::GpuMiner>> = if gpu_enabled {
        let batch = std::env::var("GPU_BATCH")
            .ok()
            .and_then(|s| s.parse::<usize>().ok());
        match gpu::GpuMiner::new(batch) {
            Ok(g) => {
                println!("🎮 GPU device: {}", g.device_name());
                println!("🎮 GPU batch:  {} nonces/dispatch", g.batch_size());
                match g.self_test() {
                    Ok(()) => println!("✅ GPU self-test passed"),
                    Err(e) => return Err(eyre!("GPU self-test FAILED — aborting: {e}")),
                }
                Some(Arc::new(g))
            }
            Err(e) => {
                eprintln!("⚠️  GPU init failed, falling back to CPU: {e}");
                None
            }
        }
    } else {
        None
    };
    #[cfg(not(feature = "gpu"))]
    let gpu_miner: Option<()> = {
        if gpu_enabled {
            eprintln!("⚠️  GPU=1 set but binary built without the `gpu` feature. Using CPU.");
        }
        None
    };

    let shutdown = Arc::new(AtomicBool::new(false));
    {
        let shutdown = Arc::clone(&shutdown);
        tokio::spawn(async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                println!("\n🛑 Ctrl-C received, stopping after current attempt...");
                shutdown.store(true, Ordering::Relaxed);
            }
        });
    }

    let session_start = Instant::now();
    let mut session_attempts: u64 = 0;
    let mut success_count: u64 = 0;
    let mut total_pfft_earned: U256 = U256::ZERO;

    while !shutdown.load(Ordering::Relaxed) {
        // --- Fetch current challenge + difficulty ---
        let challenge = match contract.currentPowChallenge(miner_address).call().await {
            Ok(v) => v._0,
            Err(e) => {
                eprintln!("❌ RPC error (currentPowChallenge): {e}");
                tokio::time::sleep(Duration::from_secs(5)).await;
                continue;
            }
        };
        let hex_zeros_u256 = match contract.currentPowHexZeros().call().await {
            Ok(v) => v._0,
            Err(e) => {
                eprintln!("❌ RPC error (currentPowHexZeros): {e}");
                tokio::time::sleep(Duration::from_secs(5)).await;
                continue;
            }
        };
        let target = difficulty_target(hex_zeros_u256);
        let difficulty_bits = hex_zeros_u256.saturating_to::<u64>() * 4;

        let backend = if gpu_miner.is_some() { "GPU" } else { "CPU" };
        println!("\n📊 Round:");
        println!("   Challenge: 0x{}...", hex_short(challenge.as_slice()));
        println!("   Difficulty: {difficulty_bits}-bit ({hex_zeros_u256} hex zeros)");
        println!("⛏️  Mining on {backend}...");

        let start_nonce_u64: u64 = rand::thread_rng().gen();
        let start_nonce = U256::from(start_nonce_u64);

        let stop_flag = Arc::new(AtomicBool::new(false));
        let attempts_counter = Arc::new(AtomicU64::new(0));

        // --- Watchdog: stats + challenge change poll ---
        let watchdog = {
            let stop_flag = Arc::clone(&stop_flag);
            let attempts_counter = Arc::clone(&attempts_counter);
            let shutdown = Arc::clone(&shutdown);
            let contract = contract.clone();
            let round_challenge = challenge;
            let round_hex_zeros = hex_zeros_u256;
            let round_start = Instant::now();
            tokio::spawn(async move {
                let mut last_print = Instant::now();
                let mut last_attempts: u64 = 0;
                let mut last_poll = Instant::now();
                loop {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    if stop_flag.load(Ordering::Relaxed) {
                        break;
                    }
                    if shutdown.load(Ordering::Relaxed) {
                        stop_flag.store(true, Ordering::Relaxed);
                        break;
                    }

                    if last_print.elapsed() >= STATS_INTERVAL {
                        let total = attempts_counter.load(Ordering::Relaxed);
                        let delta = total.saturating_sub(last_attempts);
                        let secs = last_print.elapsed().as_secs_f64().max(0.001);
                        let rate = delta as f64 / secs;
                        let elapsed = round_start.elapsed().as_secs_f64();
                        let rate_display = if rate >= 1e9 {
                            format!("{:.2} GH/s", rate / 1e9)
                        } else if rate >= 1e6 {
                            format!("{:.2} MH/s", rate / 1e6)
                        } else if rate >= 1e3 {
                            format!("{:.2} KH/s", rate / 1e3)
                        } else {
                            format!("{rate:.0} H/s")
                        };
                        eprint!(
                            "\r⚡ {:>12} | round {:>6.0}s | attempts {:>14}",
                            rate_display, elapsed, total
                        );
                        last_attempts = total;
                        last_print = Instant::now();
                    }

                    if last_poll.elapsed() >= CHALLENGE_POLL_INTERVAL {
                        last_poll = Instant::now();
                        // Difficulty can tighten as supply grows — bail out if it does.
                        if let Ok(v) = contract.currentPowHexZeros().call().await {
                            if v._0 != round_hex_zeros {
                                eprintln!(
                                    "\n🔄 Difficulty changed ({round_hex_zeros} -> {}), restarting round",
                                    v._0
                                );
                                stop_flag.store(true, Ordering::Relaxed);
                                break;
                            }
                        }
                        // Challenge rotates after each successful mint; bail if ours moved.
                        if let Ok(v) = contract.currentPowChallenge(miner_address).call().await {
                            if v._0 != round_challenge {
                                eprintln!("\n🔄 Challenge changed, restarting round");
                                stop_flag.store(true, Ordering::Relaxed);
                                break;
                            }
                        }
                    }
                }
            })
        };

        // --- Solve ---
        let mining_result: Option<Solution> = {
            let stop_flag = Arc::clone(&stop_flag);
            let attempts_counter = Arc::clone(&attempts_counter);

            #[cfg(feature = "gpu")]
            {
                if let Some(g) = gpu_miner.as_ref().cloned() {
                    let res = tokio::task::spawn_blocking(move || {
                        // GPU kernel expects `difficulty` param where valid hashes are < difficulty.
                        // Our contract check is `hash <= target`, so feed `target + 1` when possible
                        // (saturates to MAX). In practice target is never MAX so this is safe.
                        let d = target.checked_add(U256::from(1u64)).unwrap_or(U256::MAX);
                        g.mine(challenge, d, start_nonce_u64, stop_flag, attempts_counter)
                    })
                    .await?;
                    match res {
                        Ok(Some(nonce_u64)) => Some(Solution {
                            nonce: U256::from(nonce_u64),
                        }),
                        Ok(None) => None,
                        Err(e) => {
                            eprintln!("❌ GPU mining error: {e}");
                            None
                        }
                    }
                } else {
                    tokio::task::spawn_blocking(move || {
                        run_workers(
                            challenge, target, start_nonce,
                            stop_flag, attempts_counter, num_threads,
                        )
                    })
                    .await?
                }
            }

            #[cfg(not(feature = "gpu"))]
            {
                let _ = &gpu_miner;
                tokio::task::spawn_blocking(move || {
                    run_workers(
                        challenge, target, start_nonce,
                        stop_flag, attempts_counter, num_threads,
                    )
                })
                .await?
            }
        };

        stop_flag.store(true, Ordering::Relaxed);
        let _ = watchdog.await;
        let round_attempts = attempts_counter.load(Ordering::Relaxed);
        session_attempts += round_attempts;
        eprintln!();

        let Some(sol) = mining_result else {
            continue;
        };

        // --- Verify on-chain before spending gas ---
        match contract.isValidPow(miner_address, sol.nonce).call().await {
            Ok(v) => {
                if !v._0 {
                    eprintln!("⚠️  Nonce rejected by isValidPow (challenge moved?), restarting");
                    continue;
                }
            }
            Err(e) => eprintln!("⚠️  isValidPow check failed (submitting anyway): {e}"),
        }

        println!("🎉 FOUND nonce: {}", sol.nonce);

        // --- Gas (EIP-1559) ---
        let priority_gwei: f64 = std::env::var("PRIORITY_GWEI")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(2.0);
        let max_fee_gwei: f64 = std::env::var("MAX_FEE_GWEI")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(30.0);
        let priority_wei = (priority_gwei * 1e9) as u128;
        let max_fee_wei = (max_fee_gwei * 1e9) as u128;

        let mut tx = contract
            .freeMint(sol.nonce)
            .max_priority_fee_per_gas(priority_wei)
            .max_fee_per_gas(max_fee_wei);
        if let Some(g) = std::env::var("GAS_LIMIT_OVERRIDE")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
        {
            tx = tx.gas(g);
        }
        println!("💸 Gas: tip {priority_gwei} gwei, cap {max_fee_gwei} gwei");

        match tx.send().await {
            Ok(pending) => {
                let tx_hash = *pending.tx_hash();
                println!("📤 TX: https://etherscan.io/tx/{tx_hash}");
                match pending.with_required_confirmations(1).get_receipt().await {
                    Ok(receipt) => {
                        if receipt.status() {
                            println!(
                                "✅ MINT OK | block {} | gas {}",
                                receipt.block_number.unwrap_or_default(),
                                receipt.gas_used
                            );
                            success_count += 1;

                            // Refresh wallet state
                            if let Ok(v) = contract.mintedByAddress(miner_address).call().await {
                                let earned_this_round = v._0.saturating_sub(total_pfft_earned);
                                total_pfft_earned = v._0;
                                let earned_disp = earned_this_round / U256::from(10u128.pow(18));
                                let total_disp = v._0 / U256::from(10u128.pow(18));
                                println!(
                                    "💰 +{earned_disp} PFFT  |  wallet total: {total_disp} / 10000"
                                );
                                if v._0 >= U256::from(WALLET_CAP_WEI) {
                                    println!("🏁 Wallet cap reached — done!");
                                    shutdown.store(true, Ordering::Relaxed);
                                }
                            }
                        } else {
                            println!("❌ Transaction reverted");
                        }
                    }
                    Err(e) => eprintln!("❌ Receipt error: {e}"),
                }
            }
            Err(e) => eprintln!("❌ Submission failed: {e}"),
        }
    }

    let elapsed = session_start.elapsed().as_secs_f64().max(0.001);
    let rate = session_attempts as f64 / elapsed;
    println!("\n📊 Session Summary:");
    println!("   Successful mints : {success_count}");
    println!("   Total attempts   : {session_attempts}");
    println!("   Avg hash rate    : {rate:.0} H/s");
    println!("   Duration         : {elapsed:.1}s");
    let _ = CHAIN_ID; // silence unused in some configs
    Ok(())
}
