# 實驗 F3：Enriched MDL，由 LLM 依 profile 與抽樣文件補寫 instructions

> 已移除於 #31：`official-enriched-mdl`、`mqlc enrich` 與 `mdl/enriched/` 已從程式刪除。

F3（#25）讓 LLM 在 auto MDL 上補寫 instructions：欄位意義、單位、編碼的對應與可能的公式。新的 arm `official-enriched-mdl` 和 `official-auto-mdl` 一樣把 MDL 逐欄位合併進官方說明（ADR 0012），只差 instructions 多了 LLM 寫的幾條。下列做法會直接影響分數：

**產生時只看 auto MDL 與抽樣文件，不看任何 question，也不看官方說明。** 輸入是 auto MDL render 成 prompt 的全文（`MdlProject::render`：欄位、型別、presence、參照、值域與 profiler 的 instructions），加上每個 collection 依 `_id` 排序的前 3 份文件（`--documents`）；profile 排除的欄位在 find 的 projection 就擋掉，值不離開 MongoDB（ADR 0004）。文件中的陣列只留前 3 個元素、字串只留前 100 個字元，免得一份大文件佔掉 prompt。不讀 question，所以 dev 的資料庫也能產生，不算 leakage（ADR 0006）；不給官方說明，是照 #25 的輸入範圍：Enriched MDL 是「profile 推得出的知識」，和官方說明分開量。代價是 LLM 有時會重寫官方說明已有的欄位意義。

**每個資料庫產生一次並存檔，之後的 run 重複使用。** `mqlc enrich` 讀 `--mdl-dir` 的 auto MDL，寫到 `--enriched-mdl-dir`（預設 `mdl/enriched/<db_id>/`）：`mdl.json` 與 auto MDL 相同，`instructions.json` 是 profiler 的 instructions 後面接 LLM 寫的，另有 `enrichment.json` 記錄寫 instructions 的模型、時間、mqlc 版本、auto MDL 與產生 prompt 的 hash、抽樣文件數、取樣設定、usage、花費與 LLM 寫的那幾條原文。已經有 `enrichment.json` 的資料庫不再產生（`--overwrite` 才重寫）。Haiku 5.5 不收 temperature，同樣的輸入不保證得到同樣的 instructions，所以 `mdl/enriched/` commit 進 git（`mdl/auto/` 可以由 profile 重建，不 commit）。Arm 讀不到 `enrichment.json` 時以 `AskError::Knowledge` 停下，不會把一份 auto MDL 誤當成 enriched MDL 送出。

**Manifest 記錄每個資料庫寫 instructions 的模型與產生花費。** `config.enrichment` 是 `{db_id: {model, cost_usd}}`，和 `config.knowledge` 一樣續跑時可以新增資料庫、不能改變已有的。產生的花費算進 run 的花費，但不加進 `bench` 累計的花費：同一份 enriched MDL 會給好幾個 run 用，每個 run 都加一次就重複計算了。README 與完成紀錄報的是 run 花費加上產生花費。

**回覆是 JSON 字串陣列。** 從回覆的第一個 `[` 取到最後一個 `]`，前後有 code fence 或說明文字都可以；不是字串陣列或被 `max_tokens` 截斷時，該資料庫什麼都不存，指令以錯誤停下（這是產生知識的設定步驟，不是 run，沒有 ADR 0011 的「記錄並算錯」）。`mqlc enrich` 預設用 Claude Haiku 5.5，adaptive thinking、effort `medium`（與回答問題時相同，由 CLI 設定；core 的 `EnrichOptions::default()` 不送 thinking 與 effort），`max_tokens` 是 8,192 加 adaptive thinking 的 12,000。`prompt_hash` 只 hash system prompt；下面的 context 範本改了時它不會變，要看 `mqlc_version`。

產生用的 system prompt 全文：

```text
# ROLE
You document MongoDB databases for an engineer who writes aggregation pipelines from natural-language requests.

# TASK
You are given the profile of one database (each collection's fields with their types, presence, references and values), then the first documents of each collection. Write instructions that tell the engineer what the data means where the profile alone does not:
- what a field means when its name does not make it clear, and its unit;
- what coded values stand for (for example "M" and "F", or 1 for yes and 0 for no);
- how to compute a quantity the fields imply, as a formula over named fields;
- how collections relate beyond the references the profile lists.

Rules:
- Write only what the field names, values and documents support. Leave out a field whose meaning you cannot tell.
- Do not repeat what the profile already says: types, presence, value lists, references.
- Name every field by its collection and path (`collection.path`), and write each value exactly as stored.
- Each instruction is one or two sentences and stands on its own.

Reply with a JSON array of strings, one per instruction, and nothing else.
```

User turn 的開頭是 profile 與文件（`AnthropicClient` 一律在這裡標 prompt cache；每個資料庫只呼叫一次，cache 不會被讀到，這段輸入因此多付 25% 的寫入價，21 個資料庫合計不到 USD 0.05）：

```text
<Profile>
{auto MDL 的 render}
</Profile>

<Documents>
The first {N} documents of each collection in _id order; arrays are cut to their first 3 elements and strings to their first 100 characters.

Collection: {collection}
{每份文件一行 relaxed Extended JSON}
...
</Documents>
```

接著是 `Write the instructions for the database `{db_id}`.`

## 結果

21 個資料庫各產生一次（2026-12-14，`mqlc enrich` 的預設設定）：每個資料庫 7 到 67 條 instructions，合計 USD 0.22，其中 works_cycles 的 prompt 超過 100K tokens、以高價計費，佔 0.14。hockey 的回覆（含 thinking）用了 19,872 個 output tokens，離 `max_tokens` 20,192 很近，但沒有截斷。

Train 全量（`runs/f3-train-enriched`，與 baseline `runs/f1-train-official-auto-mdl-adaptive` 同設定）：Soft-EX 54.09 → 54.31（+0.23 ± 1.33，只 baseline 對 69 題、只 enriched 對 73 題，p = 0.801），Strict-EX 27.30 → 26.33（−0.96 ± 1.43，p = 0.213），Exec-Rate 99.66 → 99.21（只 baseline 能執行 8 題、反過來 0 題，p = 0.008：3 題回覆不是合法 JSON、3 題超時、1 題 `$covariancePop` 用錯、1 題在 mqlc 執行得出 76 列，計分腳本重跑時卻失敗）。未達 #22 放進 F7 的標準（+1 分且 p < 0.05）：F7 不用 Enriched MDL。

增減依資料庫分得很開：mondial_geo 多對 16、多錯 4，food_inspection_2 9 比 5，public_review_platform 9 比 21。後者的 instructions 有幾條把值域讀錯：把 `users.fans` 等只有 0、5、30、125、500 的計數說成分箱後的近似值，把 `users.average_stars` 的 0.0 說成「沒有平均」，又要模型先 trim `businesses.city` 再比對，與 profile 的「等值比對必須連空白一起寫」相反。LLM 只看得到值，猜得出編碼，也一樣猜得出錯的意義；人工 MDL 的公式與業務定義仍然得靠人寫。
