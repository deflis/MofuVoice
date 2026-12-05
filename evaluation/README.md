# ピッチシフターのオフライン評価手順

定量性能検証ガイド §4 の回帰用。固定音声の単方向変換でピッチ精度と予測音質を、同じ音声の往復変換で元の波形・スペクトルへの復元度を測る。合成倍音列で F0 計測を検証し、インパルスで遅延を測る。基準実行は 48 kHz の `phase-locked`。比較時は DSP 設定、入力ハッシュ、評価依存、集計方式を固定する。

## 最短手順

Windows x64 のリポジトリルートで PowerShell を使う。Git、mise、rustup、Visual Studio C++ Build Tools と Windows SDK を用意する。[MANIFEST.md](MANIFEST.md) の配布フォルダーから ZIP 3 本を個別にダウンロードし、表の相対パスどおりに `evaluation/source/matsukaze_voice_data/` の下へ置く。配布 ZIP はそのまま使う。すでに手元にある場合は、その `matsukaze_voice_data` のパスを `--source` に渡す。

```powershell
rustup toolchain install 1.99.1
$env:RUSTUP_TOOLCHAIN = '1.99.1'
mise -C evaluation trust
mise -C evaluation run setup
mise -C evaluation run setup:utmos
mise -C evaluation run setup:pesq  # 追加の参照指標。ビルドできない場合は省略可

$evalPy = './evaluation/.venv/Scripts/python.exe'
& $evalPy -X utf8 evaluation/scripts/corpus.py --archives --source evaluation/source/matsukaze_voice_data
$run = 'evaluation/out/phase-locked'
& $evalPy -X utf8 evaluation/scripts/evaluate.py phase-locked --output $run --utmos --dsp-args --formant preserve --analysis-window 2048 --synthesis-window 512
& $evalPy -X utf8 evaluation/scripts/report.py $run --output evaluation/out/phase-locked-report.md
```

`evaluation/mise.toml` が CPython 3.13.18 と uv 0.13.10 を固定する。`setup` は `evaluation/.venv` を作り直し、[requirements.txt](requirements.txt) に同期する。UTMOS は [requirements-utmos.txt](requirements-utmos.txt) の CPU ビルドを使う。NumPy 2.2.6 と PyTorch／TorchAudio 2.6.0 CPU は、従来の固定版に Windows x64 の CPython 3.13 向け wheel がないため採用した。`setup` を再実行した場合は、利用する追加指標のインストールも再実行する。Cargo はルートのツールチェーン指定と同じ 1.99.1 を使い、`Cargo.lock` を固定した Release・`--no-default-features` でビルドする。評価ライブラリの用途はオフライン評価だけ。

UTMOS22 Strong の初回は、[SpeechMOS v1.2.0 の固定コミット](https://github.com/tarepan/SpeechMOS/tree/ed25eacbfa42b99156c36ebec67a733b5dbb9b79) と [配布重み](https://github.com/tarepan/SpeechMOS/releases/download/v1.0.0/utmos22_strong_step7459_v1.pt) を GitHub から取得し、`evaluation/.cache/torch/` に保管する。重みの SHA-256 は読み込み前に照合し、レポートにも記録する。

## 固定入力

[MANIFEST.md](MANIFEST.md) の発話表にある 12 本を順番に使う。ITA、MANA、声優統計コーパスから各 4 本で、すべて松風の同一話者音声。`--archives` は固定の ZIP メンバーだけを読み出す。キャッシュ先は `evaluation/corpus/`。ファイルが不足している場合だけ新規作成し、使用する 12 本は毎回ハッシュを照合する。

```powershell
# 配布 ZIP の版を確認する場合は MANIFEST の ZIP 表と照合
Get-ChildItem evaluation/source/matsukaze_voice_data -Recurse -File -Filter '*.zip' | Get-FileHash -Algorithm SHA256
# 固定 WAV が揃っている場合
& $evalPy -X utf8 evaluation/scripts/corpus.py
# 展開済みの音源から不足分を再作成し、元データとの一致を確認する場合
& $evalPy -X utf8 evaluation/scripts/corpus.py --source 'C:/path/to/matsukaze_voice_data' --check-source
```

`--source` の既定値は環境変数 `MATSUKAZE_VOICE_DATA`。キャッシュのみを検証するときは引数を省き、環境変数も未設定にしておく。

ITA は mono 96 kHz IEEE float32。MANA の採用ファイルは付属 readme の記述と異なり、WAV ヘッダー上は mono 96 kHz signed PCM32。MANA は `int32 / 2^31` で正規化してから、ITA と同じ処理を行う。float64 で、リポジトリ内のローパス FIR を用いて 48 kHz に変換する。間引き倍率を `D` とすると、FIR は半径 `10D` の `sinc(n/D)` に β=5 の Kaiser 窓を掛け、係数和を 1 に正規化する。入力の範囲外は 0 とし、入力位置 0 から `D` サンプル間隔の位置を中心として畳み込む。コーパスの `D` は 2。32768 倍して最近接偶数丸めを行い、PCM16 の範囲外なら停止する。声優統計コーパスは mono 48 kHz PCM16 のサンプル値をそのまま WAV に再格納する。全体でトリム、音量正規化、追加のディザを行わない。

入力のフォーマット、フレームデータの長さ、SHA-256 は毎回検証する。ハッシュ違いは元音源と依存バージョンを確認し、該当する既存 WAV を退避してから再作成する。

## 実行と出力

基準の `phase-locked` はフォルマント保存、解析窓 2048、合成窓 512、フォルマントシフト 0 半音。その他の DSP 設定には CLI の既定値を使う。`--dsp-args` と追加の DSP フラグはコマンドの最後に指定する。

出力ディレクトリと Markdown は新規パスを指定する。`single/+4|−4|+12/<WAV stem>/` に原音コピーと変換後 WAV、`roundtrip/+4|+12/<WAV stem>/` に 1 パス目の出力コピーと最終 WAV を置く。実名は ASCII の `-4`。`control/` に 160 Hz の倍音列の変換結果、`probe_*.csv` にブロックごとの時間とインパルス位置、`results.json` に発話別の集計と環境を記録する。ブロック CSV の `block` 行は発話番号（MANIFEST 先頭が 0）とナノ秒。`impulse` 行は入力オフセット、最初の検出位置、ピーク位置、ピーク振幅の順。位置はインパルス入力サンプルからの差。

`pitch_render` は 512 サンプル単位で処理し、各パスの宣言遅延を先頭から除去する。出力は入力と同じ長さ。往復は 1 パス目の PCM16 出力を再入力し、ピッチシフトとフォルマントシフトの両方の符号を反転する。後処理で相互相関による位置補正や音量合わせを追加しない。音量とタイミングの変化も比較対象になる。

配布物、キャッシュ、生成 WAV、結果、試聴票と仮想環境は [evaluation/.gitignore](.gitignore) の対象ディレクトリに保管する。ルートの `.gitignore` には評価用の規則を置かない。

## 再現確認

同じソースリビジョン・MANIFEST・依存・DSP オプションで、別の出力先にもう一度評価する。

```powershell
$repeat = 'evaluation/out/phase-locked-repeat'
& $evalPy -X utf8 evaluation/scripts/evaluate.py phase-locked --output $repeat --utmos --dsp-args --formant preserve --analysis-window 2048 --synthesis-window 512
& $evalPy -X utf8 evaluation/scripts/compare.py $run $repeat
```

`compare.py` は発話ごとのフレーム数・有声フレーム数、出力長、宣言遅延、インパルス位置の一致を確認する。絶対許容差は F0 RMSE で 0.01 cent、LSD・SDR 系で 0.001 dB、UTMOS・STOI・PESQ で 0.001。オプション指標の計測有無も各発話で揃える。両方とも欠測の場合は比較が通るので、レポートで計測本数と欠測理由を確認する。処理時間の mean／p99 は CPU・電源設定・同時負荷に依存するため、この一致判定から外す。

## 指標と比較方法

| 指標 | 計算法 |
|---|---|
| F0 | 48 kHz の Praat 自己相関（Parselmouth、10 ms 間隔、60–650 Hz）。両端 100 ms を除き、時間グリッドが一致する前後有声フレームで `1200*log2(F0out/F0in) - 100*shift` を計算。RMSE と平均偏りはフレームをプールして求める。有声捕捉率と誤差 ±100 cent 内率は原音有声フレームを分母とする。オクターブ近傍は絶対誤差 1100–1300 cent、分母は前後有声。出力のみ有声率の分母は原音無声。full scale はシリアライズ前の絶対振幅が 1 以上のサンプル数。 |
| UTMOS | 原音と 3 条件の変換済み WAV をファイル全体で一発話ずつ採点。モデル内で 16 kHz にリサンプル。条件別の平均と、同じ発話の原音との差の平均を記録する。単一話者での予測スコアとして解釈する。 |
| Round-trip LSD | +4→−4 と +12→−12。両端 100 ms を除き、48 kHz・周期 Hann 2048・ホップ 480。原音が最大フレーム RMS から −40 dB 以内のフレームを採用。リポジトリの Rust FFT で得た単側振幅を窓和で補正し、−80 dBFS で床を設け、対数振幅差のビン方向 RMS を時間方向に平均。全帯域と 8 kHz 以下を併記する。 |
| PESQ／STOI／SDR | 往復出力と原音の両端 100 ms を除いて測定。PESQ は固定入力と同じ方式の FIR（間引き倍率 3）で 16 kHz に変換し、WB で採点する。STOI は 48 kHz でライブラリに渡す。SDR は `10*log10(sum(ref²)/sum((ref−out)²))`。SI-SDR は平均除去後の出力を原音へ射影して尺度を除去。波形指標は位相や微小な時間変化の影響も受ける。 |
| 処理時間 | 128 / 512 サンプルの各ブロックサイズごとに、各発話を新しい `AudioProcessor<f64>` で 3 周。各周の先頭 8192 サンプルと端数ブロックを除外。WAV I/O、バッファ確保、初期化、スコアリングをタイマーの外に置く。平均、上側実測順位の p99、最大、RTF（平均÷ブロック持ち時間）、時間超過数を記録。48 kHz で各ブロックの持ち時間は約 2.667 / 10.667 ms。 |
| 遅延 | 宣言値と、未トリム出力のインパルス絶対ピーク位置の差を記録。振幅 0.5、8192 サンプル後の 8 オフセット（0/32/64/96/128/256/384/480）で実行。ピーク比 −60 dB の最初の検出位置も記録。ピーク振幅が 1e−9 未満なら欠測。相対閾値の位置は波形のにじみを見る目安。 |

合成ガードでは、160 Hz の倍音列が正しく追跡されること、原音を自己比較した F0 RMSE と LSD がゼロになることを確認。DSP と独立に合成した各目標 F0 を用いて、両有声率 95% 以上かつ RMSE 5 cent 以下を確認する。実際の DSP の合成信号結果は比較結果として記録する。

比較するときは全体値とコーパス別表を照らし合わせる。F0 RMSE は有声捕捉率と一緒に読む。UTMOS／参照型指標は発話ごとの平均で、欠測数を表に出す。往復変換では誤差が一部相殺される場合があるため、単方向の音質と F0 を併用する。音質と F0 を先に比較し、同等の設定同士で処理時間を比べる。時間は同じマシン・電源プランで、他の高負荷作業を避けて再測定できる。DSP 遅延、デバイスバッファ、ドライバ報告値、実測の入出力遅延は個別に記録する。

## 欠測

- Cargo／レンダラー／コア指標が失敗したらエラーと設定を確認し、新規出力パスで再実行する。中間出力とログは確認に使える。途中の WAV を完成データとして比較しない。
- 既定のスコアリングは PESQ と STOI を試行し、`--utmos` がある場合は UTMOS も試行する。オプション指標で実行エラーが出たら Markdown の「欠測・生データ」と `optional_status` を確認する。ネットワークやモデル依存により UTMOS が動かない場合は、UTMOS なしでも単方向 WAV を出して下記の試聴を行い、試聴者数と結果を記録する。単方向の評価には単方向 WAV の試聴を使う。

## 定性的評価の再現

固定コーパスと基準ランの単方向 WAV は同じ作業ツリーに保持する。基準ランから一条件分の試聴票を作る。

```powershell
$baseline = 'evaluation/out/phase-locked'
& $evalPy -X utf8 evaluation/scripts/listening.py $baseline --shift 4 --output evaluation/out/listening-plus4
```

後続の評価ランが揃ったら、同じ発話・同じシフトの A/B を生成する。

```powershell
$candidate = 'evaluation/out/candidate'
& $evalPy -X utf8 evaluation/scripts/listening.py $baseline --candidate $candidate --shift 4 --output evaluation/out/listening-ab-plus4
```

`--shift` を省くと 3 条件を使う。シード（既定 427）で試行順と A/B の割当を固定する。音量は原音のピーク RMS から −30 dB 以内の 20 ms 区間を基準に各候補を −24 dBFS RMS に合わせる。組ごとの最大振幅が 0.95 を超える場合は両方に共通の減衰を適用する。試聴用のコピーだけにこのゲインを適用する。

試聴者は `試聴票.md` の試行順で評価し、採点を確定するまで `key.json` を開かない。自然さは 1–5、A/B の好みは A・B・同等で採点し、摩擦・破裂の明瞭さ、有声無声の接続、金属音、母音のゆらぎを時刻とともに記録する。開票後に MANIFEST の台本上の注目箇所を確認し、発話やコーパスに問題が偏るかを見る。原音は発音・録音品質の確認に使う。試聴票、割当、試聴者数と再生機器はローカルに保存する。

今回の範囲はガイド §4 の回帰指標と合成コントロール。F1–F3、MCD、スイープ、実機の往復遅延、会話しながらのモニタリングには別試験が必要。
