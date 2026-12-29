# 結果檢查看每個執行成功的 candidate，改壞時退回原本的

結果檢查（#35，實驗 G3）以 `--result-review` 開啟，與 `--arm`、`--repair`、`--value-correction` 互相獨立，預設關閉。Manifest 以 `config.result_review` 記錄；不開時不寫這個 key，之前的 manifest 照常續跑。下列做法會直接影響分數：

**每個執行成功的 candidate 都檢查一次，不只檢查可疑的。** Train 上「跑得通但沒有任何欄位對得上 gold」的 335 題（#30），結果看起來都很正常：沒有錯誤，多半也不是空的，沒有規則能挑出它們。代價是每題多一次呼叫，而且約一半的 candidate 原本是對的，可能被改壞。執行失敗的 candidate 沒有結果可看，照舊走執行錯誤修正。

**順序是 static check → 執行 → 執行錯誤修正 → 值校正 → 結果檢查，最多 1 輪。** 檢查排在最後，看到的才是要交付的結果。檢查後的新 pipeline 不再修正、不再值校正，也不再檢查：這幾輪都是替換 candidate，再跑一次就分不清是哪一步的效果。開了 `--repair static-check` 時仍對新 pipeline 做 static check，只把找到的錯誤記在 `check_errors`。

**新 pipeline 失敗時退回原本的 candidate，和值校正（ADR 0014）相反。** 值校正只在字面值不存在時觸發，那個 candidate 幾乎都是錯的，用失敗的回覆取代它沒有損失；結果檢查對每題都觸發，約一半原本是對的，用跑不通的回覆取代只會丟分。執行錯誤、回覆無法解析、被 max_tokens 截斷、含寫入 stage 都算失敗。看的是 pipeline 本身有沒有執行成功：開了 `--answer-fields` 時，只有加上答案欄位 `$project` 的 query 失敗不算，和 ADR 0016 一樣照常計分。新 pipeline 執行成功但結果為空時照樣採用：空結果可能正是答案，而「非空比較好」是在替模型猜。檢查呼叫的 API 失敗、MongoDB 連不上仍屬於基礎設施（ADR 0011），run 停下、這題不記錄。

**回了同樣的 pipeline 就保持原樣，不重跑。** 逐字比較 collection 與每個 stage，key 的順序也算（`$sort` 的順序有意義）。只改了 `ANSWER_FIELDS` 而 pipeline 相同時也算保持原樣，答案欄位不變。

**回饋給欄位名稱、總列數與前 5 列。** 字串截到 100 字元，陣列留前 3 個元素，巢狀的也一樣；截斷的規則寫在回饋裡，模型才不會把截斷當成資料的問題。欄位名稱取自所有列，不只前 5 列。列是 relaxed Extended JSON。格式：

```text
The pipeline in your reply ran. Check whether its result answers the request.

Output fields: <field>, <field>
Number of documents: <n>
First documents (at most 5; strings cut to 100 characters, arrays to 3 elements):
<document>
<document>

If the result answers the request, reply with the same answer again. If it does not, correct the pipeline and reply with the whole answer again, in the same format.
```

結果為空時，中間那一段換成一行：

```text
The pipeline returned no documents.
```

回覆格式沿用原本的，不新增語法。

**記在 `repairs`，kind 為 `result_review`，`errors` 是空的。** 呼叫方式與修正相同（ADR 0013）：多輪對話、同步、全價，batch 模式下在收回結果時呼叫；context window 放不下時不檢查。那一輪另有 `review`，`outcome` 是 `kept`（同樣的 pipeline）、`replaced`（採用新的，並記下被取代的 `collection` 與 `pipeline`）或 `failed`（退回，並記下錯誤）。被取代的 pipeline 要記下來，才能對同一份回覆計分檢查前後，算出錯變對、對變錯的題數：`score.py` 的 `result_review` 一節報告這些數字，結果檢查不算進 `repairs` 一節。

`mqlc replay` 拒絕 `--result-review`：它不呼叫 LLM，只會列出每個跑得通的 candidate。它也拒絕重播開了結果檢查的 run，和有修正的 run 一樣。
