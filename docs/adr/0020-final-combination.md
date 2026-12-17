# 實驗 F7：最後組合是 F1 的 baseline，給 evidence 的 run 用 `official-auto-mdl-evidence`

> `official-evidence` 已移除於 #31；它在 Haiku 4.5 dev 上的 61.24 仍列在 README。

F7（#29）要把 F2–F6 中在 train 上達到標準（Soft-EX ≥ +1 分且 McNemar p < 0.05，#22）的方向組合起來，在 train 跑一次、在 dev 跑兩次（給與不給 evidence）。F2 到 F6 沒有一個達到標準（README 的 Experiment F scores），下列做法由使用者在 2026-12-16 確認：

**組合就是 F1 的 baseline，train 不再重跑。** 沒有方向可以加，組合的設定就是 F1 run 3：`official-auto-mdl`、adaptive thinking、effort `medium`、batch、不 repair。Train 的「組合 run」沿用 `runs/f1-train-official-auto-mdl-adaptive`（54.09），不花錢再跑同一個設定。代價是看不到 Haiku 5.5 run 與 run 之間的變異（它不收 temperature，run 不完全可重現，#22）。

**不給 evidence 的 dev run 同時是 Haiku 5.5 的 dev baseline。** #29 要的 dev baseline「用 F1 的設定」，和不給 evidence 的組合是同一個設定，所以只跑一次，兩邊共用。

**給 evidence 的 run 用新的 arm `official-auto-mdl-evidence`，不用實驗 A 的 `official-evidence`。** 它送出 `official-auto-mdl` 的合併 MDL，再加上每題的 `mongodb_evidence`，處理方式和 `official-evidence` 相同（ADR 0012）：照原文送出，去掉空白後為空的題目不加 Evidence 區塊，prompt 和 `official-auto-mdl` 完全相同，照常計分。這樣兩個 dev run 只差 evidence 一項，可以逐題配對比較。`official-evidence` 沒有 auto MDL，和組合差了兩項；它在 Haiku 4.5 dev 上的 61.24 仍是實驗 A 的上限，README 可以並列，但不配對比較。Manifest 的 `config.knowledge` 和 `official-evidence` 一樣，在合併 MDL 之後加上該資料庫每題的 `sample_id` 與 evidence，所以 evidence 被改過時 run 拒絕續跑；`knowledge_dir` 是 `--mdl-dir`。
