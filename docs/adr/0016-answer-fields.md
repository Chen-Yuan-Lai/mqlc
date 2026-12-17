# 實驗 F4：模型列出答案欄位，一題報兩份輸出

> `--rules` 與 `--single-message` 已移除於 #31；答案欄位的 prompt 現在直接接在官方 system prompt 之後。

F4（#26）讓模型在 pipeline 之後列出答案欄位（GLOSSARY）：回答 question 所需的輸出欄位，其他輸出欄位是附帶欄位。交給使用者的 query 只輸出答案欄位。以 `--answer-fields` 開啟，與 `--arm`、`--repair`、`--rules` 互相獨立，manifest 以 `config.answer_fields` 記錄；不開時不寫這個 key，之前的 manifest 照常續跑。`mqlc replay` 拒絕 `--answer-fields`：它重播錄好的回覆，不送 prompt，錄好的回覆也沒有列答案欄位。MCP server 不受影響：它不產生 pipeline。下列做法會直接影響分數：

**答案欄位由模型標明，程式不從 schema 推斷。** 題目要哪些欄位，schema 判斷不了：同一個 `$group` 的 `_id` 有時是答案（「哪個城市」），有時只是分組用的 id。F2（ADR 0018）試過用規則叫模型少回欄位，Soft-EX 下降、Strict-EX 大升：模型把 gold 剛好有的輔助欄位也丟了。F4 讓模型照舊寫 pipeline，另外標出答案，兩份輸出都計分，看得出丟欄位的代價。

**Prompt 接在官方 system prompt 之後，空一行；有 `--rules` 時接在規則之後。** 和規則一樣對每題都相同，跟著 prompt cache 走，不改變 schema 區塊與問題區塊。`--single-message` 時跟著 system prompt 移到 user turn 開頭。全文：

````text
# ANSWER FIELDS

After AGGREGATION_PIPELINE, add one more constant to the code:

```python
ANSWER_FIELDS = ["<field_1>", "<field_2>"]
```

ANSWER_FIELDS lists the fields of the pipeline's output documents that answer the request. Leave out every other output field, such as ids or values the pipeline only uses to filter, sort or join, unless the request asks for them. The pipeline may keep those fields when it needs them: only the fields in ANSWER_FIELDS are returned to the user.
````

不要求欄位順序：官方 `compare_fuzzy` 依值配對欄位，不看欄名與順序，`$project` 也不會照列出的順序重排欄位。

**解析照 ADR 0010 寬鬆處理。** 從行首的 `ANSWER_FIELDS = [` 取到對應的 `]`，接受和 pipeline 一樣的 Python 寫法（單引號、`#` 註解、結尾逗號）；名稱前的 `$` 拿掉，空白名稱與重複的跳過。沒有這一行、不是字串陣列，或列出的是空陣列時，視為所有輸出欄位都是答案欄位：交給使用者的就是原本的 pipeline。答案欄位寫錯不會讓整個回覆變成 parse 錯誤：pipeline 本身照常執行、計分。修正與值校正的回饋都要求「reply with the whole answer again, in the same format」，修正後的回覆同樣要列答案欄位；記錄的是最後一個 candidate 列的。

**IR 推出最後一個 stage 的輸出欄位；列出的欄位不在裡面時，是 static check 錯誤。** `Pipeline::check_answer_fields` 用 static check 同一套形狀推導（ADR 0003），對每個答案欄位查最後一個 stage 之後的文件有沒有這個路徑。只在 `--repair static-check` 下檢查，錯誤的 kind 是 `unknown_answer_field`，和其他 static check 錯誤一起走現有的修正迴圈：回饋開頭同樣是「The pipeline in your reply does not fit the MongoDB schema description:」，每個錯誤一行，訊息是

```text
ANSWER_FIELDS lists `{field}`, but `{field}` does not exist in {出處}
```

`{出處}` 與 unknown_field 相同，例如「the documents after stage 1 ($group)」或沒有 stage 時的「collection `animals`」；路徑經過一個純量時，和 unknown_field 一樣在後面接「 (`{上層路徑}` is {型別})」，例如「 (`a` is string)」。答案欄位的路徑有數字部分（`items.0`）時，`$project` 把數字當欄名，取不到陣列元素，所以不管形狀，訊息是

```text
ANSWER_FIELDS lists `{field}`, but `$project` cannot pick an array element by its position
```

IR 讀不懂的 stage（raw stage）之後的輸出不知道，不檢查；pipeline 本身的 static check 錯誤只報一次，不因為答案欄位重報。沒開 static check 時不檢查：列了輸出沒有的欄位，交給使用者的輸出就少了那一欄，照常計分。

**交給使用者的 query 是 pipeline 加一個只留答案欄位的 `$project`。** `{"$project": {"_id": 0, "<field_1>": 1, ...}}`；答案欄位有 `_id` 或 `_id.` 開頭的路徑時不寫 `"_id": 0`（同時寫會 path collision）；某個欄位在另一個列出的欄位底下（`a` 與 `a.b`）時只留上層的。`mqlc ask` 印出這個 query 與它的結果，exit code 仍依原本 pipeline 的執行結果。

**每題記兩份輸出，兩份都計分。** `results.jsonl` 的 `pipeline` 是寬輸出（模型寫的 pipeline，不移除），列了答案欄位時另記 `answer_fields`、`answer_pipeline`（移除後的輸出）與 `answer_row_count`；mqlc 執行原本的 pipeline 成功後才執行 `answer_pipeline`，連不上 MongoDB 時照 ADR 0011 停下。`score.py` 對兩份輸出各跑一次官方比對，`scores.jsonl` 與 `summary.json` 多出 `answer_exec_ok`／`answer_exec_rate`、`answer_soft_ex`、`answer_strict_ex`；沒列答案欄位的紀錄只有一份輸出，這三個值與寬輸出相同。所以沒開 F4 的 run 也有這三個值（就是寬輸出），`compare.py` 對 #26 之前計分的 run 也這樣補，六個分數都能和 baseline 分別配對比較。

**README 並列四個數字：寬輸出的 Soft-EX／Strict-EX、移除後的 Soft-EX／Strict-EX。** 主要報告用寬輸出的 Soft-EX 和移除後的 Strict-EX：前者是論文的指標，寫明是「允許附帶欄位」的分數；後者是使用者實際拿到的輸出、不允許多出欄位的分數。移除後的 Soft-EX 幾乎只會因為丟了 gold 要的欄位而比寬輸出低（多出欄位本來就不扣分；只有附帶欄位讓官方比對在型別檢查就失敗時，移除才會讓它變對），所以不拿它當主要分數；寬輸出的 Strict-EX 不受答案欄位影響，只在 prompt 改變模型寫法時變動。

## 結果

Train 全量（`runs/f4-train-answer-fields`，與 baseline `runs/f1-train-official-auto-mdl-adaptive` 同設定：`official-auto-mdl`、Haiku 5.5 adaptive thinking、effort `medium`、batch、不開修正，所以答案欄位的 static check 沒有執行）。模型在 1,762 題裡有 1,761 題列了答案欄位，平均 1.43 個。和 baseline 配對比較（`scoring/compare.py`）：

| 輸出 | Soft-EX | 差 | 只 baseline 對／只 F4 對 | p | Strict-EX | 差 | 只 baseline 對／只 F4 對 | p |
|---|--:|--:|--:|--:|--:|--:|--:|--:|
| 寬輸出 | 54.09 → 53.12 | −0.96 ± 1.28 | 75／58 | 0.165 | 27.30 → 40.12 | +12.83 ± 1.96 | 56／282 | <0.001 |
| 移除後 | 54.09 → 52.33 | −1.76 ± 1.30 | 84／53 | 0.010 | 27.30 → 45.57 | +18.27 ± 2.01 | 31／353 | <0.001 |

Exec-Rate 99.66 → 99.49（只 baseline 能執行 6 題、反過來 3 題，p = 0.508），移除後的輸出沒有一題比寬輸出多出執行失敗。花費 USD 0.64，加 20 題 smoke 共 0.67。

要求列答案欄位本身就改變了模型寫 pipeline 的方式：寬輸出的附帶欄位已經變少（Strict-EX +12.8），和 F2 的規則一樣，Soft-EX 沒有顯著變化。移除附帶欄位再讓 Strict-EX 多 5.5 分，代價是 15 題的 Soft-EX（丟掉的欄位正是 gold 有的），只有 1 題因為移除而變對。主要報告的兩個數字是寬輸出的 Soft-EX 53.12（允許附帶欄位）與移除後的 Strict-EX 45.57。Soft-EX 未達 #22 放進 F7 的標準（+1 分且 p < 0.05）。

第二個 run（`runs/f4-train-answer-fields-static-check`）加上 `--repair static-check`，量答案欄位的 static check：1,762 題裡沒有一題被回饋 `unknown_answer_field`，也沒有一題帶著它執行（IR 完整讀懂 87.8% 的 candidate，其餘的輸出不知道、不檢查）。從移除後的輸出抽 400 題回到 MongoDB 查，有 6 題列出的欄位在每一列都沒有，都是資料本身沒有值（例如那份文件沒有 `middleName`），static check 看不到。和第一個 run 比，六個分數都沒有差別（p ≥ 0.27）；和 baseline 比是寬輸出 Soft-EX 52.55（−1.53 ± 1.26，p = 0.022）、移除後 Strict-EX 45.23（+17.93 ± 2.02，p < 0.001），但 baseline 沒開修正，這一行混了兩個改變。花費 USD 0.66；F4 四個 run（兩個 smoke）合計 1.36。
