# 實驗 F2：通則規則接在 system prompt 之後，只寫不碰欄位選擇的慣例

> 已移除於 #31：`--rules` 與 `rules.rs` 已從程式刪除。

F2（#24）把從 Haiku 5.5 baseline（`runs/f1-train-official-auto-mdl-adaptive`）在 train 答錯的 809 題整理出的回答慣例加進 prompt，以 `--rules general` 選擇，與 `--arm`、`--repair` 互相獨立。Manifest 以 `config.rules`（`general`）記錄；不開時不寫這個 key，#24 之前的 manifest 照常續跑。規則文字寫在 core（`rules.rs`），跟修正回饋一樣隨程式版本固定，manifest 不另記 hash。迭代時改的是同一個 `general`，所以三個抽樣 run（`runs/f2-iter1` 到 `f2-iter3`）的 manifest 分不出版本：哪個 run 送了哪一版，以本 ADR 下面的表與全文為準。下列做法會直接影響分數：

**規則接在官方 system prompt 之後，空一行。** 規則對每一題都一樣，放在 system prompt 跟著 prompt cache 走，不改變 schema 區塊與問題區塊，所以和 baseline 只差這一段文字。`--single-message` 時規則跟著 system prompt 一起移到 user turn 開頭；`mqlc replay` 拒絕 `--rules`，因為它重播錄好的回覆，不送 prompt，量不到規則的效果。

**規則不提任何資料庫、collection 或欄位名稱。** 例子只用泛稱，所以同一段文字可以原樣用在 dev 的資料庫，不算 leakage（ADR 0006）。規則是看 train 的錯題寫的，迭代只用 train。

**只留不改變「回哪些欄位」的規則。** 第一版有一條「問 which/who 時回名稱，只有問 id 才回 id」，第二版改成「回命名實體的欄位、不要串接」：兩版都讓模型的輸出變精簡，丟掉 gold 剛好有的輔助欄位，Soft-EX 下降、Strict-EX 大幅上升。選欄位是 F4（#26，答案欄位）的範圍，F2 不碰；也不寫「多回幾個欄位」之類只為了迎合 Soft-EX 的規則（#22 的不在範圍內）。

**迭代三次，每次用不同的 400 題抽樣，最後一版跑 train 全量。** 每次都和 baseline 在同一批題目上配對比較（`scoring/compare.py`），抽樣用 `--draw 400 --seed 1/2/3`，避免對同一批題目過度擬合。

| 版本 | 抽樣 | Soft-EX baseline → 規則 | 只 baseline 對 | 只規則對 | p | Strict-EX baseline → 規則 |
|---|---|--:|--:|--:|--:|--:|
| v1：11 條 | seed 1 | 54.50 → 53.75 | 21 | 18 | 0.749 | 29.00 → 47.50 |
| v2：拿掉 distinct 計數，改寫回名稱 | seed 2 | 52.75 → 50.50 | 25 | 16 | 0.211 | 27.75 → 37.00 |
| v3（定版）：再拿掉三條 | seed 3 | 54.75 → 56.00 | 15 | 20 | 0.500 | 26.25 → 44.75 |

v1 拿掉的「how many X 數 distinct 的 X」：模型把「多少筆交易」也改成數不重複的顧客。v2 之後拿掉的「先比較每份文件存的值，只有問總數或平均才依實體加總」、「不加題目沒說的條件（不排除 null、不限定類型）」：後者讓 null 值成為排序或分組的第一名。也試過但沒加的：依第一個輸出欄位排序（評分看列的順序，但 train 的 gold 多列結果裡只有 104 條以排序收尾、741 條沒有）、儲存的百分比直接相乘不除以 100（只是某個資料庫的 gold 寫法，算術上是錯的）。

定版在 train 全量（`runs/f2-train-rules`）：Soft-EX 54.09 → 53.41（−0.68 ± 1.50，只 baseline 對 97 題、只規則對 85 題，p = 0.415），Strict-EX 27.30 → 41.66（+14.36 ± 2.00，p < 0.001）。三個抽樣的 +1.25 到 −2.25 都在取樣變異之內，全量的 Soft-EX 沒有差別，未達 #22 放進 F7 的標準（+1 分且 p < 0.05）：F7 不用 `--rules`。Strict-EX 的增加來自模型少回附帶欄位，不是答對更多題；這個效果留給 F4 的答案欄位處理。

定版送出的規則全文（接在官方 system prompt 之後，中間空一行）：

```text
# ANSWERING CONVENTIONS

Follow these conventions unless the request says otherwise:
- Superlatives: when the request asks for the single item with the most, highest, lowest, first or last value, `$sort` on that value and `$limit: 1`; do not return the tied items or a ranked list. For a top N, `$limit: N`.
- Values named in the request: match them with equality, written exactly as the schema description shows the stored values. Do not use regular expressions, case-insensitive matching, or a list of related values unless the request asks for a partial match (contains, starts with, like).
- Percentages are part / whole * 100. A ratio, rate or proportion that the request does not call a percentage is part / whole.
- "The difference between A and B" is A - B, in the order the request names them.
- Never round a computed number.
- Return one row per answer item, with each requested value as a top-level field: do not collect result rows into arrays with `$push` or `$addToSet`, and do not leave values inside a compound `_id`. A field stored as an array is returned as stored.
- Dates stored as strings: compare them as strings in the stored format, with a range for a year or month (`$gte` the first day, `$lt` the first day of the next period), not a regular expression.
```


v1 送出的全文（seed 1）：

```text
# ANSWERING CONVENTIONS

Follow these conventions unless the request says otherwise:
- Counting: "how many X" counts distinct X. When the documents record events or links about X (orders, visits, reviews, memberships), count the distinct ids of X, not the documents.
- Superlatives: when the request asks for the single item with the most, highest, lowest, first or last value, `$sort` on that value and `$limit: 1`; do not return the tied items or a ranked list. For a top N, `$limit: N`.
- Rank or compare the values stored in each document. Sum or average them per entity first only when the request asks for a total, an overall or an average figure.
- Values named in the request: match them with equality, written exactly as the schema description shows the stored values. Do not use regular expressions, case-insensitive matching, or a list of related values unless the request asks for a partial match (contains, starts with, like).
- Add no condition the request does not state: do not exclude nulls, zeros or empty values, and do not restrict to a type or status, unless the request asks for it.
- Percentages are part / whole * 100. A ratio, rate or proportion that the request does not call a percentage is part / whole. "A times B" in a comparison is A / B.
- "The difference between A and B" is A - B, in the order the request names them.
- Never round a computed number.
- Return one row per answer item, with each requested value as a top-level field: do not collect items into arrays with `$push` or `$addToSet`, and do not leave values inside a compound `_id`.
- When the request asks which or who without naming the attribute to return, return the entity's name; return an id only when the request asks for an id, number or code.
- Dates stored as strings: compare them as strings in the stored format, with a range for a year or month (`$gte` the first day, `$lt` the first day of the next period), not a regular expression.
```

v2（seed 2）拿掉 Counting 那一行，並把兩行換成：

```text
- Return one row per answer item, with each requested value as a top-level field: do not collect result rows into arrays with `$push` or `$addToSet`, and do not leave values inside a compound `_id`. A field stored as an array is returned as stored.
- When the request asks which or who without naming the attribute to return, return the fields that name the entity, as stored: keep name parts such as first and last name as separate fields, without concatenating them.
```

v3（定版）再拿掉 v2 的「Rank or compare…」、「Add no condition…」、「When the request asks which or who…」三行，以及百分比那行最後的「"A times B" in a comparison is A / B.」，就是上面的全文。
