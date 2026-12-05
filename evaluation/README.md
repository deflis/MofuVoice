# ピッチシフターのオフライン評価手順

定量性能検証ガイド §4 の回帰用。固定音声の単方向変換でピッチ精度と予測音質を、往復変換で元の波形・スペクトルへの復元度を測る。あわせて合成倍音列で F0 計測を検証し、インパルスで遅延を測る。基準実行は 48 kHz の `phase-locked`。比較時は DSP 設定・入力ハッシュ・評価依存・集計方式を固定する。

対象外（別試験が必要）: F1–F3、MCD、スイープ、実機の往復遅延、会話しながらのモニタリング。

## 環境構築

Windows x64 のリポジトリルートで PowerShell を使う。Git、mise、Visual Studio C++ Build Tools、Windows SDK を用意する。Rust／Python／uv および評価ライブラリの固定バージョンはルートの [mise.toml](../mise.toml) と [evaluation/mise.toml](mise.toml)、[requirements.txt](requirements.txt)、[requirements-utmos.txt](requirements-utmos.txt) を正とする。評価ライブラリの用途はオフライン評価だけ。

```powershell
mise install
mise -C evaluation trust
mise -C evaluation run setup
mise -C evaluation run setup:utmos
mise -C evaluation run setup:pesq  # 追加の参照指標。ビルドできない場合は省略可
```

- `setup` は `evaluation/.venv` を作り直し、[requirements.txt](requirements.txt) に同期する。`setup` を再実行した場合は、利用する追加指標（`setup:utmos` / `setup:pesq`）も再実行する。
- Cargo はルートの `mise.toml` で固定したツールチェーンを使い、`Cargo.lock` を固定した Release・`--no-default-features` でビルドする。
- UTMOS22 Strong の初回実行時は、[SpeechMOS の固定コミット](https://github.com/tarepan/SpeechMOS/tree/ed25eacbfa42b99156c36ebec67a733b5dbb9b79) と配布重みを GitHub から取得し、`evaluation/.cache/torch/` に保管する。重みの SHA-256 は読み込み前に照合し、レポートにも記録する。

## 基本ワークフロー

### 1. 固定コーパスの準備と検証

[MANIFEST.md](MANIFEST.md) の配布フォルダーから ZIP 3 本（ITA・MANA・声優統計コーパス、各 4 本・計 12 本の松風音声）をダウンロードし、表の相対パスどおりに `evaluation/source/matsukaze_voice_data/` 配下へ置く。配布 ZIP は展開せずそのまま使える。すでに展開済みの音源がある場合は、そのルートパスを `--source`（または環境変数 `MATSUKAZE_VOICE_DATA`）に渡す。

```powershell
$evalPy = './evaluation/.venv/Scripts/python.exe'

# 配布 ZIP から固定 WAV を生成・検証
& $evalPy -X utf8 evaluation/scripts/corpus.py --archives --source evaluation/source/matsukaze_voice_data

# 生成済みキャッシュ（evaluation/corpus/）のみ検証
& $evalPy -X utf8 evaluation/scripts/corpus.py

# 展開済み音源から不足分を再作成し、元データとの一致を確認
& $evalPy -X utf8 evaluation/scripts/corpus.py --source 'C:/path/to/matsukaze_voice_data' --check-source
```

- キャッシュ先は `evaluation/corpus/`。不足分のみ新規作成し、使用する 12 本は毎回フォーマット・フレーム長・SHA-256 を検証する。
- ハッシュ違いが出た場合は元音源と依存バージョンを確認し、該当する既存 WAV を退避してから再作成する。

### 2. 評価実行とレポート生成

出力ディレクトリとレポート Markdown は新規パスを指定する。基準の `phase-locked` はフォルマント保存、解析窓 2048、合成窓 512、フォルマントシフト 0 半音とし、追加の DSP フラグは `--dsp-args` の後ろ（コマンド末尾）に渡す。

```powershell
$run = 'evaluation/out/phase-locked'
& $evalPy -X utf8 evaluation/scripts/evaluate.py phase-locked --output $run --utmos --dsp-args --formant preserve --analysis-window 2048 --synthesis-window 512
& $evalPy -X utf8 evaluation/scripts/report.py $run --output evaluation/out/phase-locked-report.md
```

### 3. 再現確認

同じソースリビジョン・MANIFEST・依存・DSP オプションで別出力先に再実行し、`compare.py` で一致を確認する。

```powershell
$repeat = 'evaluation/out/phase-locked-repeat'
& $evalPy -X utf8 evaluation/scripts/evaluate.py phase-locked --output $repeat --utmos --dsp-args --formant preserve --analysis-window 2048 --synthesis-window 512
& $evalPy -X utf8 evaluation/scripts/compare.py $run $repeat
```

- 発話ごとのフレーム数・有声フレーム数・出力長・宣言遅延・インパルス位置の一致と、オプション指標の計測有無の一致を確認する。
- 絶対許容差: F0 RMSE `0.01 cent`、LSD・SDR 系 `0.001 dB`、UTMOS・STOI・PESQ `0.001`。
- 処理時間の mean / p99 は CPU・電源設定・同時負荷に依存するため一致判定から外す。

### 4. 定性的評価（試聴票の生成）

基準ランおよび比較対象ランの単方向 WAV からブラインド試聴票を作る。`--shift` を省くと 3 条件（+4 / −4 / +12）すべてを対象にする。

```powershell
$baseline = 'evaluation/out/phase-locked'
# 単一条件の試聴票
& $evalPy -X utf8 evaluation/scripts/listening.py $baseline --shift 4 --output evaluation/out/listening-plus4

# A/B 比較の試聴票
$candidate = 'evaluation/out/candidate'
& $evalPy -X utf8 evaluation/scripts/listening.py $baseline --candidate $candidate --shift 4 --output evaluation/out/listening-ab-plus4
```

- シード（既定 427）で試行順と A/B 割当を固定し、試聴用コピーのみ音量を正規化する（組ごとのピーク超過時は共通減衰）。
- 試聴者は `試聴票.md` の順で評価し、採点確定まで `key.json` を開かない。自然さは 1–5、A/B の好みは A・B・同等で採点し、摩擦・破裂の明瞭さ、有声無声の接続、金属音、母音のゆらぎを時刻とともに記録する。開票後に MANIFEST の台本上の注目箇所と照らし合わせる。

## 指標の定義と比較方法

| 指標 | 概要・計算法 |
|---|---|
| F0 | 48 kHz の Praat 自己相関（Parselmouth、10 ms 間隔、60–650 Hz）。両端 100 ms を除き、前後有声フレームで `1200*log2(F0out/F0in) - 100*shift` を計算。RMSE・平均偏り・有声捕捉率・±100 cent 内率・オクターブ近傍（1100–1300 cent）・出力のみ有声率・full scale 数を記録。 |
| UTMOS | 原音と 3 条件の変換済み WAV を一発話ずつ採点（モデル内で 16 kHz にリサンプル）。条件別平均と原音との差の平均を記録。 |
| Round-trip LSD | +4→−4 と +12→−12。両端 100 ms を除き、周期 Hann 2048・ホップ 480 で原音が最大フレーム RMS から −40 dB 以内のフレームを採用。対数振幅差のビン方向 RMS を時間平均（全帯域と 8 kHz 以下を併記）。 |
| PESQ / STOI / SDR | 往復出力と原音の両端 100 ms を除いて測定。PESQ は 16 kHz（SciPy 1/3）で WB、STOI は 48 kHz で算出。SDR と尺度不変の SI-SDR を併記（位相や微小な時間変化の影響も受ける）。 |
| 処理時間 | 128 / 512 サンプルの各ブロックサイズごとに各発話を 3 周し、I/O・初期化・スコアリングを除いて平均・p99・最大・RTF・時間超過数を記録。 |
| 遅延 | 宣言値と未トリム出力のインパルス絶対ピーク位置の差、およびピーク比 −60 dB の最初の検出位置を記録。 |

- **合成ガード**: 160 Hz の倍音列で F0 追跡・自己比較ゼロ誤差を確認し、DSP と独立に合成した目標 F0 で両有声率 95% 以上かつ RMSE 5 cent 以下を確認する。
- **比較の観点**: 全体値とコーパス別表を照らし合わせ、F0 RMSE は有声捕捉率と一緒に読む。往復変換では誤差が相殺される場合があるため、単方向の音質と F0 を併用する。音質と F0 を先に比較し、同等条件で処理時間を比べる。DSP 遅延・デバイスバッファ・ドライバ報告値・実測の入出力遅延は個別に記録する。
- **欠測時の扱い**: Cargo・レンダラー・コア指標が失敗したらエラーと設定を確認して新規出力パスで再実行する（途中の WAV を完成データとして比較しない）。オプション指標（PESQ / STOI / UTMOS）でエラーが出た場合はレポートの「欠測・生データ」と `optional_status` を確認する。UTMOS が動かない場合は単方向 WAV の試聴で代替し、試聴者数と結果を記録する。

## 出力構成とキャッシュ

- `single/+4|-4|+12/<WAV stem>/`: 原音コピーと単方向変換後 WAV（先頭の宣言遅延を除去済み）
- `roundtrip/+4|+12/<WAV stem>/`: 1 パス目出力コピーと往復変換後 WAV（後処理の位置補正・音量合わせは行わない）
- `control/`: 160 Hz 倍音列の変換結果
- `probe_*.csv`: ブロックごとの処理時間とインパルス位置
- `results.json`: 発話別集計と実行環境メタデータ
- 配布物・キャッシュ・生成 WAV・結果・試聴票・仮想環境は [evaluation/.gitignore](.gitignore) の対象ディレクトリに保管する（ルートの `.gitignore` には評価用規則を置かない）。
