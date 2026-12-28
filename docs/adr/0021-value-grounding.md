# 值對應查 profile 時寫好的值索引，字詞用 n-gram 抽，不呼叫 LLM

值對應（#34，實驗 G2）以 `--value-grounding` 開啟，是旗標不是 arm，可以疊在任何 `--arm` 上，預設關閉。Manifest 以 `config.value_grounding` 記錄；不開時不寫這個 key，之前的 manifest 照常續跑。它和值校正（ADR 0014）的分界：值對應在生成前、只看 question，值校正在執行後、只看 pipeline 裡不存在的字面值。下列做法會直接影響分數：

**查事先寫好的值索引，送出 prompt 時不打 MongoDB。** `mqlc profile` 對每個資料庫寫出 `<mdl-dir>/<db_id>/values.json`。即時查的話，每題幾十個字詞、每個都要對所有字串欄位做不分大小寫的 regex，在大 collection 上會超時（ADR 0014 記過 60 秒仍不夠的例子）；batch 模式又要在送出前組好全部 prompt。索引是檔案，內容就能算進 knowledge hash：索引變了，`bench` 拒絕續跑。沒有 `values.json` 時和缺 MDL 一樣，run 停下、不記錄（ADR 0011）。

**索引只收相異值超過 20 個的欄位。** 收這些欄位（null 不算一個值）裡的字串；20 個以內的，MDL 已經列出整個值域。有兩個例外沒有補：其中有超過 40 字元的字串時，MDL 不列值域，索引也不收；`official` arm 的 prompt 沒有 MDL，這些值只靠官方說明。每個欄位最多 50,000 個值，取 `_id` 順序先看到的，範圍和 profile 相同（每個 collection 前 100,000 份文件）。相異字串平均超過 100 字元的欄位是長文，question 的字詞不會等於它，整個跳過。`--exclude` 的欄位從未讀出，索引裡也沒有。值照原樣存，連前後空白也保留，因為等值比對必須一起寫。索引另外收集，不改 `mdl.json`：`official-auto-mdl` 的 prompt 和 F1 baseline 完全相同，比較才只差這個旗標。

**字詞用 1～4-gram 抽，不用 LLM。** LLM 抽取每題多一次呼叫，抽取錯誤又會和生成錯誤混在一起，同一題每次的結果也不同。question 依空白切成詞，去掉詞兩端的標點；連續一到四個詞就是一個 n-gram，取 question 裡的原文，中間的標點保留（`Smith, Alice`）。整個 n-gram 都是停用詞或數字（沒有任何字母的詞）才丟掉，所以 `Isle of Man`、`Division 2` 找得到，`of`、`2008` 不會拿去比。

停用詞全文：

```text
a about above after all also am among an and any are as at be been before being below between both but by can could did do does doing during each either for from further had has have having he her here hers him his how i if in into is it its itself me more most my no nor not of off on once only or other our out over own please same she should so some such than that the their them then there these they this those through to too under until up very was we were what when where whether which while who whom whose why will with would you your
```

**Jaro-Winkler ≥ 0.9 才列，最多 10 行。** 比對前兩邊都轉小寫、去掉前後空白。依相似度由高到低排，不分大小寫完全相同的是 1.0，自然在最前面；同分時較長的值在前，再依索引順序（collection、欄位、值），所以每次結果相同。同一個值在不同欄位各佔一行：值屬於哪個欄位正是要補的資訊。

區塊放在 question block 之前，schema 與 system prompt 不變，prompt cache 不受影響。沒有相符的值時整個區塊不加，prompt 和不開時完全相同。送出的格式：

```text
Values in the database that match words in the question:
<collection>.<field>: "<value>"
<collection>.<field>: "<value>"

<Natural Language Request>
...
```

`mqlc replay` 拒絕 `--value-grounding`：它重播錄好的回覆，不送 prompt，量不到效果。

## 結果

Train 全量（`runs/g2-train-value-grounding`，與 baseline `runs/f1-train-official-auto-mdl-adaptive` 只差 `--value-grounding`）：1,762 題中 1,542 題加了區塊。Soft-EX 54.09 → 55.05（+0.96 ± 1.38，只 baseline 對 68 題、只值對應對 85 題，p = 0.196），Strict-EX 27.30 → 30.31（+3.01 ± 1.51，p < 0.001）。未達 #30 的標準（+1 分且 p < 0.05）：G5 的組合不用 `--value-grounding`。從 baseline 到這個 run，「結果為空」從 106 題降到 81 題，「跑得通，但列出的資料不對」是 693 對 696 題，沒有減少，而值對應要補的正是這一類；「執行失敗」從 6 題到 11 題（Exec-Rate −0.28 ± 0.37，p = 0.227）。

送出前在 train 離線檢查過這 1,762 題的區塊（一次性的 script，沒有進 repo）：gold 用到、索引裡也有的字面值（含字母的字串）983 個，區塊裡有 793 個（81%）；763 題列滿 10 行，其中不少是一般字詞碰巧像某個值（`country` 對到 `Coun`）。
