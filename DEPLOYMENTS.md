# Deployments

Bosphorus instances on the LEZ testnet (`https://testnet.lez.logos.co`). Programs are immutable: a new build means a new deployment.

## testnet, LEZ v0.4.1 (2026-12-07, `scripts/onboard-deploy.sh`, commit 881ab10)

The deployment Basecamp 0.4.0 uses by default (`kTestnetSettings` in
`basecamp/bosphorus-core/src/bosphorus_module.cpp`; scan markets from block 4425).

| What | Id |
|---|---|
| lending (LLTV 80%, IRM 2–112% APR, kink at 80%) | `Public/8JZQ6TiRuVbSsHJQq3GiCh7qvtUJoeQ3uc9MTXsu2w8h` |
| USDC/WETH market (borrow USDC against WETH, max price age 2 h) | `ef1accf674f4a8626440b5aca855ed65f2c94a96847276aa020c97aadbd02aa7` |
| USDC/WBTC market (borrow USDC against WBTC, max price age 2 h) | `237eef4b9efd76e1444248f0b2a451f43b0d4d35bf256128cab40f0e7ef8d91f` |
| USDC token | `Public/HR8UTAjpFHZiZW7oiK6nSQZscRYzbJuDAJGJjY4NuGDc` |
| WETH token | `Public/GAKQnJnUydrRQVQTGhJaPNfTVSqrJFrYY6VsdKXpajcZ` |
| WBTC token | `Public/DuGpyZ9d9nATZPdAZSBSJn4LjsuUU8CvWw3LbModAtp1` |
| oracle | `Public/Ki66obViSwU5Gq4a6GPeecJpsY5spgjUzHomSEYeARp` |
| WETH/USDC feed | `Public/Dcv6qwyAyxD2qD6UHorj9U29Xf7iyc7pEZA5TuwqWMeP` |
| WBTC/USDC feed | `Public/5Lyx3MYsumuJUvM9aV5YGNhV2fKezLk7FpTL9mMsDFnb` |
| feed publisher (Coinbase prices, hourly, `scripts/publish-prices.sh`) | `Public/BmjpNNmJuX6fdBDAumkCYJdzLz48Y26Zxc3hinBWK4gz` |
| faucet (daily drops of USDC, WETH, WBTC and native gas) | `Public/C1bKwgDBAqbprm1feJG61LJeSqFV16DBpts7E3PRJjNC` |
| faucet gas custody | `Public/G1seL5vzmXv9Px5LKVg9yB5wWnVPGfgh55cyPCxF497t` |
| admin, fee recipient, voucher minter | `Public/8JkmjAM5QsCK4RpJ1CWvnHeJ3KcP8Pviyq8bTBmSaVXy` |
| TKA token (phase 5, no market) | `Public/5hURr7HcfCymk4cRiicWUMErxbJYng9gKDKzprKtzGRG` |

Each market was seeded with 100,000 USDC of supply.

Gas voucher server: `https://173-249-63-108.sslip.io` (`bos voucher serve` behind Caddy;
`/health`, `/stock`). Vouchers hold 40,000,000 native each. First stock: 8 vouchers minted
2026-12-08 in blocks 9583–9602 (fee 5,163,400 each).

Image ids (`bos programs`):

```
token a8badeb8d4d622b63c67fcc6a115d4d13226fbcc7dd96d36e41c1e738885ba04 367032 bytes
oracle 9097ec8ac46efc3114aaf51b432df6af5782b746140afde185b2fc0cea8c038f 362908 bytes
lending acd04e2b976e70110ef71af71121f610d0d79bfbfbd6bd710704343c75473721 614392 bytes
pool 7903589153ab72716ef1e8e6bfd7a76555b2ca61ab9cdca608e87791a4cd3431 479868 bytes
faucet 23e749323269b0624bc8c9949f7fc1d4ab27648b45966777bfc7d99348923c10 395916 bytes
```

## testnet, LEZ v0.3.1 (2026-10-20, commit e881180; gone with the v0.4 chain reset)

| What | Id |
|---|---|
| TKA token (collateral, 6 decimals) | `Public/2f3fofoDVYvep1V6J6awofLTiKomTdK8SVqc32kVTvVn` |
| TKB token (loan, 6 decimals) | `Public/o9pMMUqQpk3ufwdYXNje4TE9z8mQuB2VUPJY9nrcin5` |
| oracle | `Public/9x2KRzv2VK8BTm73rg6yzfjm3CKPmFvvzXjTNd6htJTs` |
| TKA/TKB feed (publisher `Public/7qJobryqwqQij19AEnkVzDL8qF9gwjpbWa49XnvmwKuS`) | `Public/GtEyQFa4xyDbRbns2HjSgsiQ5kuB8LmCRByUdSnhFh7U` |
| lending | `Public/8mnAx1h5Utbi1XCMUaHdACn6qM87Sek9NgKvdy2ewRKF` |
| TKB/TKA market (LLTV 80%, 2–112% APR kink at 80%, max price age 1 h) | `47dd288d6a29322c30d29644eeb83e1857e1d3dd96fc468138f02f0d28c34de9` |
| admin, fee recipient, mint authority | `Public/7qJobryqwqQij19AEnkVzDL8qF9gwjpbWa49XnvmwKuS` |

Image ids (`bos programs`; ELFs in `.testnet/elfs/`):

```
token 9226815c27c47bcac958dbaa4e50fde3dc12e01c5fb9b47874c2a165f238f734 343004 bytes
oracle 29cd0aa12b1710e12f7a126b568b36fe9da428b435abf1c5b889a69e6d31a512 349380 bytes
lending a995342c10373a3b0e004ae670b5ab281c2a6c944d25f413f3af580cdc91db7d 546160 bytes
```
