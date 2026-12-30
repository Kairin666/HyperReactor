# Generated budget-modes tables (from raw_budget_modes.json; do not edit by hand)

Scene: multi_region; K=8; 1 warmup + 5 measured fresh-Host runs per condition; 32 conditions, 160 measured runs. All bytes are exact req.body UTF-8 bytes; age values are P50 over repeats unless marked max.

## Table B0. Frozen candidate costs (oldest first; candidate indices 0..7)

| encoding | image w x h | data URL bytes (per candidate) | total bytes | visual tokens (per candidate, Host deepseek estimate) | total tokens |
|---|---|---|---:|---|---:|
| raw | 1280 x 720 | 168543, 168163, 168595, 169707, 170123, 171171, 172347, 172295 | 1360944 | 559, 559, 559, 559, 559, 559, 559, 559 | 4472 |
| grid | 1282 x 722 | 289075, 289555, 289179, 290683, 291095, 291563, 293279, 293383 | 2327812 | 561, 561, 561, 561, 561, 561, 561, 561 | 4488 |

## Table B1. Trigger max_bytes thresholds cutting unpinned K=8 to the last m candidates

| encoding | m | max_bytes limit | delivered candidates | delivered | dropped | req.body bytes | image URL bytes | round_input_tokens | degraded |
|---|---:|---:|---|---:|---:|---:|---:|---:|---|
| raw | 4 | 685936 | 4;5;6;7 | 4/8 | 4 | 691373 | 685936 | 3688.0 | the capture budget dropped 4 oldest unpinned image(s) |
| raw | 2 | 344642 | 6;7 | 2/8 | 6 | 349211 | 344642 | 2362.0 | the capture budget dropped 6 oldest unpinned image(s) |
| raw | 1 | 172295 | 7 | 1/8 | 7 | 176430 | 172295 | 1699.0 | the capture budget dropped 7 oldest unpinned image(s) |
| grid | 4 | 1169320 | 4;5;6;7 | 4/8 | 4 | 1178601 | 1169320 | 4784.0 | the capture budget dropped 4 oldest unpinned image(s) |
| grid | 2 | 586662 | 6;7 | 2/8 | 6 | 593153 | 586662 | 2910.0 | the capture budget dropped 6 oldest unpinned image(s) |
| grid | 1 | 293383 | 7 | 1/8 | 7 | 298479 | 293383 | 1973.0 | the capture budget dropped 7 oldest unpinned image(s) |

## Table B2. Trigger max_tokens thresholds cutting unpinned K=8 to the last m candidates

| encoding | m | max_tokens limit | visual tokens per image | delivered candidates | delivered | dropped | req.body bytes | round_input_tokens | degraded |
|---|---:|---:|---:|---|---:|---:|---:|---:|---|
| raw | 4 | 2236 | 559 | 4;5;6;7 | 4/8 | 4 | 691373 | 3688.0 | the capture budget dropped 4 oldest unpinned image(s) |
| raw | 2 | 1118 | 559 | 6;7 | 2/8 | 6 | 349211 | 2362.0 | the capture budget dropped 6 oldest unpinned image(s) |
| raw | 1 | 559 | 559 | 7 | 1/8 | 7 | 176430 | 1699.0 | the capture budget dropped 7 oldest unpinned image(s) |
| grid | 4 | 2244 | 561 | 4;5;6;7 | 4/8 | 4 | 1178601 | 4784.0 | the capture budget dropped 4 oldest unpinned image(s) |
| grid | 2 | 1122 | 561 | 6;7 | 2/8 | 6 | 593153 | 2910.0 | the capture budget dropped 6 oldest unpinned image(s) |
| grid | 1 | 561 | 561 | 7 | 1/8 | 7 | 298479 | 1973.0 | the capture budget dropped 7 oldest unpinned image(s) |

## Table B3. pinned=true with Trigger max_images=2 (K=8)

| encoding | case | pinned candidates | delivered candidates | image_count | dropped | req.body bytes | newest age P50 ms | oldest anchor age P50 ms | oldest underlying frame age P50 ms | pinned outside delivered | degraded |
|---|---|---|---|---:|---:|---:|---:|---:|---:|---|---|
| raw | unpinned_control | - | 6;7 | 2 | 6 | 349211 | 1.084 | 63.584 | 63.584 | - | the capture budget dropped 6 oldest unpinned image(s) |
| raw | pin_oldest1 | 0 | 0;7 | 2 | 6 | 345406 | 1.348 | 438.848 | 438.848 | - | the capture budget dropped 6 oldest unpinned image(s) |
| raw | pin_oldest2 | 0;1 | 0;1 | 2 | 6 | 341274 | 376.289 | 438.789 | 438.789 | - | the capture budget dropped 6 oldest unpinned image(s) |
| raw | pin_newest1 | 7 | 6;7 | 2 | 6 | 349211 | 1.436 | 63.936 | 63.936 | - | the capture budget dropped 6 oldest unpinned image(s) |
| raw | pin_oldest3_over | 0;1;2 | 0;1;2 | 3 | 5 | 510303 | 313.779 | 438.779 | 438.779 | - | the capture budget of 2 images cannot be met: every remaining image is pinned | the capture budget dropped 5 oldest unpinned image(s) |
| grid | unpinned_control | - | 6;7 | 2 | 6 | 593153 | 1.323 | 63.823 | 251.323 | - | the capture budget dropped 6 oldest unpinned image(s) |
| grid | pin_oldest1 | 0 | 0;7 | 2 | 6 | 588945 | 1.298 | 438.798 | 626.298 | - | the capture budget dropped 6 oldest unpinned image(s) |
| grid | pin_oldest2 | 0;1 | 0;1 | 2 | 6 | 585114 | 376.290 | 438.790 | 626.290 | - | the capture budget dropped 6 oldest unpinned image(s) |
| grid | pin_newest1 | 7 | 6;7 | 2 | 6 | 593153 | 1.236 | 63.736 | 251.236 | - | the capture budget dropped 6 oldest unpinned image(s) |
| grid | pin_oldest3_over | 0;1;2 | 0;1;2 | 3 | 5 | 875686 | 313.857 | 438.857 | 626.357 | - | the capture budget of 2 images cannot be met: every remaining image is pinned | the capture budget dropped 5 oldest unpinned image(s) |

## Table B4. Simultaneous budgets and cross-level min() (K=8, all unpinned)

| encoding | case | trigger max_images | trigger max_bytes | trigger max_tokens | host max_bytes | host max_tokens | delivered candidates | delivered | dropped | req.body bytes | round_input_tokens | degraded |
|---|---|---:|---:|---:|---:|---:|---|---:|---:|---:|---:|---|
| raw | img4_bytes2_tokens4 | 4 | 344642 | 2236 | - | - | 6;7 | 2/8 | 6 | 349211 | 2362.0 | the capture budget dropped 6 oldest unpinned image(s) |
| raw | img6_bytes4_tokens4 | 6 | 685936 | 2236 | - | - | 4;5;6;7 | 4/8 | 4 | 691373 | 3688.0 | the capture budget dropped 4 oldest unpinned image(s) |
| raw | img1_bytes4_tokens4 | 1 | 685936 | 2236 | - | - | 7 | 1/8 | 7 | 176430 | 1699.0 | the capture budget dropped 7 oldest unpinned image(s) |
| raw | trigger_img4_host_bytes2 | 4 | - | - | 344642 | - | 6;7 | 2/8 | 6 | 349211 | 2362.0 | the capture budget dropped 6 oldest unpinned image(s) |
| raw | trigger_img4_host_tokens2 | 4 | - | - | - | 1118 | 6;7 | 2/8 | 6 | 349211 | 2362.0 | the capture budget dropped 6 oldest unpinned image(s) |
| grid | img4_bytes2_tokens4 | 4 | 586662 | 2244 | - | - | 6;7 | 2/8 | 6 | 593153 | 2910.0 | the capture budget dropped 6 oldest unpinned image(s) |
| grid | img6_bytes4_tokens4 | 6 | 1169320 | 2244 | - | - | 4;5;6;7 | 4/8 | 4 | 1178601 | 4784.0 | the capture budget dropped 4 oldest unpinned image(s) |
| grid | img1_bytes4_tokens4 | 1 | 1169320 | 2244 | - | - | 7 | 1/8 | 7 | 298479 | 1973.0 | the capture budget dropped 7 oldest unpinned image(s) |
| grid | trigger_img4_host_bytes2 | 4 | - | - | 586662 | - | 6;7 | 2/8 | 6 | 593153 | 2910.0 | the capture budget dropped 6 oldest unpinned image(s) |
| grid | trigger_img4_host_tokens2 | 4 | - | - | - | 1122 | 6;7 | 2/8 | 6 | 593153 | 2910.0 | the capture budget dropped 6 oldest unpinned image(s) |

## Table B5. Per-delivered-image age P50 ms (max ms) for the pinned and combo cases

| encoding | family | case | delivered candidates | image ages P50 ms by delivered position (max ms) |
|---|---|---|---|---|
| raw | pinned | unpinned_control | 6;7 | 63.58 (63.96), 1.08 (1.46) |
| raw | pinned | pin_oldest1 | 0;7 | 438.85 (438.90), 1.35 (1.40) |
| raw | pinned | pin_oldest2 | 0;1 | 438.79 (438.84), 376.29 (376.34) |
| raw | pinned | pin_newest1 | 6;7 | 63.94 (64.07), 1.44 (1.57) |
| raw | pinned | pin_oldest3_over | 0;1;2 | 438.78 (438.97), 376.28 (376.47), 313.78 (313.97) |
| raw | combo | img4_bytes2_tokens4 | 6;7 | 63.46 (63.49), 0.96 (0.99) |
| raw | combo | img6_bytes4_tokens4 | 4;5;6;7 | 188.52 (188.55), 126.02 (126.05), 63.52 (63.55), 1.02 (1.05) |
| raw | combo | img1_bytes4_tokens4 | 7 | 0.96 (1.10) |
| raw | combo | trigger_img4_host_bytes2 | 6;7 | 63.53 (63.93), 1.03 (1.43) |
| raw | combo | trigger_img4_host_tokens2 | 6;7 | 63.50 (63.53), 1.00 (1.03) |
| grid | pinned | unpinned_control | 6;7 | 63.82 (64.20), 1.32 (1.70) |
| grid | pinned | pin_oldest1 | 0;7 | 438.80 (438.82), 1.30 (1.32) |
| grid | pinned | pin_oldest2 | 0;1 | 438.79 (438.88), 376.29 (376.38) |
| grid | pinned | pin_newest1 | 6;7 | 63.74 (63.76), 1.24 (1.26) |
| grid | pinned | pin_oldest3_over | 0;1;2 | 438.86 (439.27), 376.36 (376.77), 313.86 (314.27) |
| grid | combo | img4_bytes2_tokens4 | 6;7 | 63.45 (63.84), 0.95 (1.34) |
| grid | combo | img6_bytes4_tokens4 | 4;5;6;7 | 189.01 (189.46), 126.51 (126.96), 64.01 (64.46), 1.51 (1.96) |
| grid | combo | img1_bytes4_tokens4 | 7 | 1.21 (1.38) |
| grid | combo | trigger_img4_host_bytes2 | 6;7 | 63.46 (63.80), 0.96 (1.29) |
| grid | combo | trigger_img4_host_tokens2 | 6;7 | 63.59 (63.77), 1.09 (1.27) |
