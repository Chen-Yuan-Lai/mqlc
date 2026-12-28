# 實驗 F6：N 個 candidate，各自修正後依執行結果投票

> `--rules` 已移除於 #31。

F6（#28）讓每題產生 N 個 candidate（GLOSSARY），再用執行結果 **投票**（GLOSSARY）選出一個當答案。以 `--candidates N` 開啟（預設 1），與 `--arm`、`--repair`、`--value-correction`、`--rules`、`--answer-fields` 互相獨立。manifest 以 `config.candidates` 記錄 N；N 為 1 時不寫這個 key，之前的 manifest 照常續跑。N 大於 1 時另以 `config.grouping` 記錄分群規則（#33 起為 `column_subset`，見下）；#33 之前的投票 run 沒有這個 key，續跑時設定不符而被拒絕，免得一個 run 混用兩種分群。`mqlc replay` 拒絕 `--candidates`：它重播錄好的回覆，不取樣。F6 不送任何新的文字給模型，沒有要引用的 prompt。下列做法會直接影響分數：

**N 個 candidate 用同一個 request 取樣，不做 LLM 評審。** 每個 candidate 都是同一個 prompt 的獨立回覆，用模型預設的 sampling（Haiku 5.5 不接受 temperature）。temperature 為 0 時 N 個回覆幾乎相同，投票沒有意義，所以 CLI 拒絕 `--candidates` 大於 1 又送 temperature 0 的設定。batch 模式把一題的 N 個 request 放進同一個 batch，`custom_id` 是 sample id，第 k 個（k ≥ 1）後面加 `-k`，所以 N 為 1 的 run 和之前一樣；N 個 request 的 prompt 完全相同，都走 prompt cache。prompt 太長的題不送出，N 個 candidate 都記成 `skipped_context_overflow`。另外找一個 LLM 從 candidate 中挑答案，是另一個要量的變因，也會讓結果依賴評審模型，所以不做。

**每個 candidate 各自走完 static check、修正與值校正，才投票。** 修正次數上限照 ADR 0013 與 0014，對每個 candidate 分別計算。只用 candidate 的第一個回覆來投票，修正就只能改善被選中的那一個；各自修正後，一個執行失敗的 candidate 也可能修好，加入正確的那一群。代價是修正的 sync 呼叫最多變成 N 倍，但 F5 的修正很少（每 1,762 題約 15 輪）。

**分群比較的是交給使用者的輸出，比法和計分相同。** 用 `Answer::delivered_rows`，也就是 F4（ADR 0016）移除附帶欄位後的結果；沒列答案欄位時就是 pipeline 本身的結果。這樣附帶欄位不同、答案相同的 candidate 算同一群。兩份結果同群的條件仿照官方 `compare_fuzzy` 的 `allow_column_subset`（G1，#33 起），兩個方向都試，有一個方向成立就同群：

- 列數相同；一方（較窄的一方）的欄數不多於另一方；
- 巢狀文件與陣列攤平成每條路徑一欄，缺的欄位當 null；
- 欄位不看名稱，依值配對：較窄一方的每一欄取另一方第一個排序後的值全部相符、還沒配對的欄；另一方多出的欄不比；
- 列不看順序：兩邊依配好的欄排序後，逐列相符；
- 數值不分 BSON 型別，容許和 Soft-EX 相同的誤差（`|a − b| ≤ 0.01 + 0.01·|b|`）；日期依毫秒比較。

沒有欄位的結果（列都是空文件）只和同樣沒有欄位的結果同群，不算任何結果的子集，比照 `compare_fuzzy` 判空的 df_A 不相符。

#33 之前（F6 的 `runs/f6-train-n5`）要求欄數也相同：多帶一個欄位的正確答案被拆成兩群，見下面的結果。改成子集是因為 Soft-EX 本身允許預測多出欄位；要對照的是同一份 candidate 在兩種分群下的投票，所以用 `mqlc revote` 重新投票，不重新取樣。

**同群裡交付哪一個，沿用下面的平手規則，不看欄位多寡。** 一群裡可能有欄數不同的 candidate；挑欄位最多的一個會讓 Soft-EX 較容易判對，但那是依評分規則選答案（#30 不在範圍內），所以不做。
和 `compare_fuzzy` 不同的地方：字串不轉成數值或日期，不做 nested array 的 explode 第二次比對，兩份空結果算相同（`compare_fuzzy` 一律判空的 gold 不相符）。這些只影響哪些 candidate 同群，不影響計分；計分仍是 `score.py` 呼叫官方腳本。

列排序是精確的全序，容許誤差只在排好之後逐列比對：兩份結果的排序欄若有在誤差內、卻不完全相等的值，列序可能錯開，本該同群的結果會被分開。這很少見，代價只是少一票。

容許誤差與欄位子集都沒有遞移性（A 是 B 的子集、也是 C 的子集，B 和 C 卻可能互不相容），所以依序分群：每個 candidate 和現有各群的第一個成員比，加入第一個相同的群，否則自成一群。群依出現順序編號。執行失敗的 candidate（parse 錯誤、執行錯誤、寫入 stage、被截斷）沒有結果，不屬於任何群。

**選最大的一群；平手時依序偏好：通過 static check、沒觸發值校正、結果非空；再平手取序號最小的。** 實作上每個 candidate 有一個排序鍵：（所在群的大小，越大越好；最後仍有 static check 錯誤；觸發過值校正；結果為空或執行失敗；序號），取最小的。所以同一群裡也依同樣的偏好選出代表，不同群大小相同時比的是各自最好的成員。沒有 candidate 執行成功時，每個的群大小都是 0，依同樣的偏好選，通常就是序號 0。沒開 static check 時每個 candidate 都算通過；沒開值校正時都算沒觸發。「結果非空」只是平手時的偏好：照 #28 的字面，三個空結果的群仍勝過兩個非空結果的群，即使官方計分幾乎不會把空結果算對。

**每個 candidate 都記在 `results.jsonl`，`candidate` 欄位是序號。** N > 1 時每筆紀錄多兩個欄位：`voted`（是否被選中，每題恰好一筆是 `true`）與 `vote_group`（群的編號，沒執行成功時沒有）。一題的 N 筆紀錄在投票後一次寫入；一題要 N 個 candidate 都記下才算答完。被 kill 時只會留下最後一題不完整，續跑時連同半行一起截掉重問。batch 裡一題只要有一個 request 沒拿到回覆，整題都不記錄，續跑時 N 個 request 全部重送；已經拿到的回覆就浪費了，但這種情況很少。

**計分只算選出的 candidate，另報第一個 candidate 與 oracle。** `score.py` 對每個 candidate 都跑官方比對，寫進 `scores.jsonl`（帶 `voted` 與 `vote_group`），但 Soft-EX、Strict-EX、Exec-Rate 與 F4 的兩份輸出分數只算 `voted` 的紀錄。`summary.json` 的 `vote` 另外有：

- `first`：只看 candidate 0，也就是同一個 run 在 N = 1 時的分數；
- `oracle`：N 個中有任一個答對就算對，是任何選法的上限；
- `voted_group_size`：選中的群有幾個 candidate，各有幾題。

`errors` 只算選中的紀錄；花費、修正報告與 static check 的覆蓋率算所有 candidate。`compare.py` 對有投票的 run 取選中的 candidate 配對；`--a-candidate k`／`--b-candidate k` 改取第 k 個。和 N = 1 配對比較時，直接用同一個 run 的 candidate 0（`--b-candidate 0`）：每個 candidate 都是同一個 request 的獨立取樣，candidate 0 就是一個 N = 1 的 run，不用另外花錢，也沒有不同時間取樣的差異。

**`mqlc revote <run> --out <new>` 用現在的分群重新投票，不花 API。** core 的 `bench::revote` 讀已完成 run 的每個 candidate，在 MongoDB 重跑各自交付的 pipeline（有答案欄位時是 `answer_pipeline`，否則 `pipeline`；記錄為沒執行成功的不重跑），重新分群、依上面的規則選，寫出新的 run 目錄：`results.jsonl` 是原紀錄，只改 `voted` 與 `vote_group`；`manifest.json` 是原 manifest，多一個 `revote`（`from` 是來源 run 目錄，`grouping` 是 `column_subset`）；`config` 照抄來源，所以來源是 #33 之前的 run 時沒有 `config.grouping`，新 run 的票以 `revote.grouping` 為準。來源 run 目錄不動，`scores.jsonl` 不複製，新 run 要另外計分。在來源 run 執行成功、重跑時卻失敗的 candidate（例如負載下超過時限）不屬於任何群，`revote` 印出它們的數量；資料庫無法連線時停止，不寫任何東西（ADR 0011）。一個 candidate 的 run 沒有投票可重來，目的地已有 run 時也拒絕。新 run 的紀錄保留原本的 `cost_usd`，所以 `score.py` 印出的花費是來源 run 的花費，不是 revote 花的（revote 不花 API）；`--spend-limit` 加總時跳過 manifest 有 `revote` 的 run，不重複計算。

## 結果

train 全量，N = 5，Haiku 5.5，`--arm official-auto-mdl --repair static-check --value-correction --answer-fields`，batch，花費 USD 3.26（README「Experiment F scores」）。投票後 Soft-EX 54.09、交付輸出 Strict-EX 47.05；同一個 run 的 candidate 0 是 54.43 與 46.88。投票對 candidate 0 的 Soft-EX 是 −0.34（23 題對 29 題，p = 0.488），對 baseline 是 +0.00（p = 1.000），沒有達到進入最終組合的門檻（+1 分、p < 0.05），所以 F6 不進 F7。

oracle 是 60.61 Soft-EX，candidate 之間確實有投票沒選到的正確答案（115 題）。主要原因在分群：有 116 題答對的 candidate 被分到不只一群，其中 110 題是交付的欄位數不同。分群要求欄數相同，Soft-EX 卻允許預測多出欄位，所以多帶一個欄位的正確答案被拆成兩群，票就分散了。若要再試投票，分群應該改成和 Soft-EX 一樣允許欄位子集，這是另一個要量的變因。

batch 模式：N = 5 的 8,810 個請求超過 Message Batches API 單一 batch 256 MB 的上限，第一次送出時被拒（413），沒有花費。之後改成依請求文字大小拆成多個 batch（每批最多 128 MB 文字，一題的 N 個 request 一定在同一批），這次 run 拆成 6 個 batch。

## G1 的結果（#33）

在 `runs/f6-train-n5` 上以 `mqlc revote`（51c8c06）用欄位子集的分群重新投票，寫到 `runs/g1-train-n5-revote`，沒有花 API（README「Experiment G scores」）。1,762 題中有 82 題換了 candidate；沒有任何 candidate 在 F6 執行成功、重跑時卻失敗。投票後 Soft-EX 54.31，對 F6 原本的投票 +0.23（15 題對 11 題，p = 0.557），對 F1 baseline +0.23 ± 1.30（p = 0.797），沒有達到 #30 的標準，G1 不進組合。

oracle 是 60.56，比投票高 6.25 分（F6 是 6.52 分），共 110 題有 candidate 答對、選中的卻答錯（F6 是 115 題；和上面 F6「110 題是交付的欄位數不同」是不同的量，數字剛好相同）：

- 31 題（F6 是 26 題）：答對的 candidate 就在選中的群裡，交付的卻是另一個。同群的 candidate 欄數可能不同，平手規則選中的那個在 Soft-EX 下不相符（沒有逐題查原因；較窄的 candidate 少了 gold 要的欄位是一種可能）。依欄位多寡挑選是依評分規則選答案，#30 排除在外。
- 79 題（F6 是 89 題）：答對的 candidate 都不在選中的群裡，投票本身輸了。

合併群後，輸掉投票的少了 10 題，同群卻交付錯的多了 5 題；oracle 本身因重跑少了 1 題，所以淨增 4 題（15 題對 11 題）。

重跑的漂移：分群只會合併、不會拆開，所以 F6 同群的兩個 candidate 在 revote 後應該仍然同群。有 12 題不是這樣，這 12 題交付的 pipeline 都是 `$sort` 之後接 `$limit`，排序欄有同值時，每次執行取到的列可能不同。其中 4 題的投票因此換了 candidate，算在上面的 82 題裡。計分時也會重跑 pipeline，所以同一份 candidate 兩次計分本來就可能不同（oracle 從 60.61 變成 60.56）。
