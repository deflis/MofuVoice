# 松風 固定評価コーパス

松風音声読み上げデータ。収録・配布は松風（待ち人）。配布フォルダー `matsukaze_voice_data` から下表の ZIP 3 本を取得する。ITA と MANA の音声は CC BY、声優統計コーパスの音声は CC BY-SA 4.0。各配布フォルダーの `licence.txt` を参照。[松風の配布告知](https://x.com/mochi_jin_voice/status/1424789247014309888)・[配布フォルダー](https://drive.google.com/drive/folders/1hIPDU2blUdWr_YyweaohsbYVT8Z62Qgy)

| 配布フォルダーからの相対パス | 配布 ZIP の SHA-256 |
|---|---|
| ITAコーパス/ITAコーパス読み上げ音声.zip | 9eac0fb41f415f23c20701baf465cc9b3aa79c86b90f65ac3928ae86d8fef0d8 |
| MANAコーパス/MANAコーパス読み上げ音声.zip | 2c73c60cb5c7c823c42819569db0b3b7d655c09b3ea3692478ddb2c89f28d686 |
| 声優統計コーパス/声優統計コーパス読み上げ音声.zip | b6993fdc8386dcd7ca4eab591875447cc79e9402ee90849379a1a6d68775ffde |

表の ZIP を取得できない場合は、上記のハッシュと一致する手元の配布物を用意する。ZIP のハッシュは版の識別用。展開済みの音源で再現する場合も、下表の変換後ハッシュで照合する。

ITA は 96 kHz mono float32、MANA は 96 kHz mono PCM32 として読み込む。MANA は `int32 / 2^31` で正規化する。両者は float64 で SciPy の `resample_poly(x, 1, 2)`（Kaiser 窓 β=5、範囲外は 0）を適用し、32768 倍して最近接偶数に丸める。PCM16 の範囲外はエラーとする。声優統計コーパスの 48 kHz mono PCM16 は元のサンプル値を WAV に再格納する。

ITA、MANA、声優統計コーパスの各 4 本。同一の日本語男性話者。選定理由は台本に基づき、音素境界は未計測。[ITA 台本](https://github.com/mmorise/ita-corpus/tree/994844bcac6925c900fd4ab45beab11b0b9ea7bd)・[MANA 台本](https://github.com/shirowanisan/coeiroink-corpus-manager/blob/2cf2f847b2b6c6266677d95272e303723e0afc9f/mana-corpus/mana-corpus.txt)・[声優統計コーパス台本](https://hiroshiba.github.io/voiceactress100_ruby/)

展開済みパスは `matsukaze_voice_data` からの相対パス。ZIP のメンバー名は先頭のコーパス名を除いたパスを使い、MANA だけは `MANAコーパス読み上げ音声/` を付ける。WAV 名を発話 ID とし、表の順番を全条件で使う。SHA-256 は変換後の 48 kHz mono PCM16 WAV ファイル全体の値。

| WAV | 展開済みパス | SHA-256 | 秒 | 選定理由 |
|---|---|---|---:|---|
| racitation002.wav | ITAコーパス/raciation/racitation002.wav | a0c7b6b1dd928e3944134497ad817b8761a9f04a5a96f81ea4a7c9e81bef2337 | 3.410 | ツァ・ツォの連続、シ→タ |
| racitation049.wav | ITAコーパス/raciation/racitation049.wav | 53d84d9abfd458b73fabeac917d3e9d9549ad6ecf2bc3272f8b507d99e8c4b7f | 3.324 | シャ・チョの摩擦／破擦、シ→ジ |
| racitation155.wav | ITAコーパス/raciation/racitation155.wav | ac12acea22fd79a4ac22eac9c565b9442eb1627616235aef56744147303f8c08 | 3.869 | シ・ヒ・スとッコの閉鎖 |
| racitation318.wav | ITAコーパス/raciation/racitation318.wav | b77b4f2be525ff0396c6d88b06a1f5de759e1f5ddcf6cf2a2baba2efe1372799 | 3.711 | ヒ・フ・フェの摩擦とチ |
| AISATSU_008.wav | MANAコーパス/AISATSU/AISATSU_008.wav | adead6c6a668c59922a80917afe44901bd4ec7a8d0ac102b9787fe1e5730c044 | 2.415 | フィ・ク・ショを含む挨拶文 |
| QUESTION_002.wav | MANAコーパス/QUESTION/QUESTION_002.wav | b4470eb58fc69b0ae4339aaf296eefbe4fcbc23da26ba7423474c20dd9bf3c6a | 3.297 | ク・ツ・デ・ス・カの切替と疑問調 |
| QUESTION2_054.wav | MANAコーパス/QUESTION2/QUESTION2_054.wav | 8a956d5113c13b97e5a2ada795c983046e6dc8bf17761f78ab94ada4f0ab3607 | 2.519 | フュ→ジョ、シ→ズと疑問調 |
| SETSUZOKU_004.wav | MANAコーパス/SETSUZOKU/SETSUZOKU_004.wav | 0a09f9af82d38ae868c136f75b19c7a9e5b6f552a0f07af2e6960d7d5f937fce | 5.236 | ッテ・ッタ・ッケの閉鎖と連続発話 |
| matsukaze-14.wav | 声優統計コーパス/音素バランス文100_普通/matsukaze-14.wav | f2ca6f441fe27fd12beca6105d4eace18b0267a789157f261fb428775cc842a0 | 4.528 | クィの語頭、ファ・ショ・シの摩擦 |
| matsukaze-25.wav | 声優統計コーパス/音素バランス文100_普通/matsukaze-25.wav | 2bf2c085b8bcce649874bc0197aa228429987383c6488d79c19e00665ba00abf | 5.360 | ヒョ・シの摩擦、ト・タ・ガの破裂 |
| matsukaze-33.wav | 声優統計コーパス/音素バランス文100_普通/matsukaze-33.wav | 0b44a7b12080f890a404cdba7166c4c2725c908d0d426d272e5d2dd8be638f60 | 5.245 | プロダクションの破裂・摩擦、グ・キの切替 |
| matsukaze-34.wav | 声優統計コーパス/音素バランス文100_普通/matsukaze-34.wav | adb3799b672a73b721de9a3cec9f283a9fca1893356a252bba78e3aaae08b3f3 | 5.245 | チョ・ショ・シの破擦／摩擦と長母音 |
