# ピッチシフターのオフライン評価手順

- **対象**: 単方向変換のピッチ精度（F0）・予測音質（UTMOS）、往復変換の復元度（LSD / PESQ / STOI / SDR / SI-SDR）、フォルマントシフト精度（F1–F3、オプション）、合成倍音列での F0 検証、処理時間、インパルスによる遅延測定
- **対象外**: MCD、スイープ、実機の往復遅延、会話しながらのモニタリング（別試験で実施）

リポジトリルートで評価用の仮想環境（`evaluation/.venv`）を有効化して実行します。
環境の準備は [mise の評価タスク](mise.toml) の `setup` で行い、追加指標は `setup` 後に `setup:utmos` と `setup:pesq` で導入できます（`mise -C evaluation run <タスク名>`）。
有効化する代わりに、例の `python` を Windows では `./evaluation/.venv/Scripts/python.exe`、POSIX シェルでは `./evaluation/.venv/bin/python` に置き換えて実行できます。

## 1. 固定コーパスの準備

[MANIFEST.md](MANIFEST.md) の配布フォルダーから ZIP 3 本（ITA・MANA・声優統計コーパス）を取得し、表の相対パスどおりに `evaluation/source/matsukaze_voice_data/` へ配置します（ZIP は展開不要）。展開済み音源を使う場合は `--source` または環境変数 `MATSUKAZE_VOICE_DATA` で指定します。

```sh
# 配布 ZIP から固定 WAV を生成・検証
python -X utf8 evaluation/scripts/corpus.py --archives --source evaluation/source/matsukaze_voice_data

# 生成済み WAV（evaluation/corpus/）の検証のみ。MATSUKAZE_VOICE_DATA は未設定
python -X utf8 evaluation/scripts/corpus.py

# 展開済み音源から不足分を再作成し、元データとの一致を確認
python -X utf8 evaluation/scripts/corpus.py --source <展開済み音源のパス> --check-source
```

ハッシュ不一致が出た場合は、該当 WAV を `evaluation/corpus/` から退避して再作成してください。

### 別のコーパスを使う場合

発話 WAV を 48 kHz・mono PCM16 で用意し、評価時に `--corpus-dir` でディレクトリを指定します。直下の WAV をファイル名順に処理します。各 WAV は 11,648 フレーム以上にしてください。STOI や PESQ を測る場合は、数秒程度の発話を使ってください。

```sh
# 変換が必要なときは出力先ディレクトリを作成し、FFmpeg などで WAV を用意
ffmpeg -i utterance.flac -ac 1 -ar 48000 -c:a pcm_s16le evaluation/source/my-corpus/utterance.wav
python -X utf8 evaluation/scripts/evaluate.py phase-locked --corpus-dir evaluation/source/my-corpus --output evaluation/out/custom
python -X utf8 evaluation/scripts/report.py evaluation/out/custom --output evaluation/out/custom-report.md
python -X utf8 evaluation/scripts/listening.py evaluation/out/custom --corpus-dir evaluation/source/my-corpus --shift 4 --output evaluation/out/custom-listening
```

評価結果にはファイル名と各 WAV の SHA-256 から求めた入力一覧のハッシュを記録します。再現比較や試聴票の生成には同じ名前・同じ内容の WAV を使ってください。

## 2. 評価実行とレポート生成

第 1 引数にアルゴリズム名（`--pitch-algorithm` のキー）を指定し、出力ディレクトリとレポート Markdown には新規パスを指定します。追加の DSP フラグは `--dsp-args` の後ろ（コマンド末尾）に渡します（`--pitch`・`--pitch-algorithm`・`--formant-shift` は `--dsp-args` には渡せず、`--formant-shift` は `evaluate.py` 側のオプションで指定します）。

評価用バイナリ `mofu-eval`（レンダリングと計測を兼ねる単一バイナリ）は既定で `evaluation/out/tools` に共有され、Git の `HEAD`／ソース差分／`Cargo.lock`／`rustc` が変わらない限り再ビルドしません。並列評価も同じ `--tools-dir` を共有してください（アルゴリズムごとに `CARGO_TARGET_DIR` を分ける必要はありません）。先に一度だけ用意する場合は `--prepare-tools`（最新なら再利用）、強制再ビルドは `--rebuild-tools` です。

```sh
# 任意: 共有ツールを先に用意
python -X utf8 evaluation/scripts/evaluate.py --prepare-tools

python -X utf8 evaluation/scripts/evaluate.py phase-locked --output evaluation/out/phase-locked --utmos --dsp-args --formant preserve --analysis-window 2048 --synthesis-window 512
python -X utf8 evaluation/scripts/report.py evaluation/out/phase-locked --output evaluation/out/phase-locked-report.md
```

- 実行途中でエラーが出た場合は途中出力を使わず、新規出力パスで再実行してください。
- オプション指標（PESQ / STOI / UTMOS）の欠測は、レポートの「欠測・生データ」または `results.json` の `optional_status` で確認できます。UTMOS は `--utmos` 指定時のみ実行され、初回実行時にモデル重みを `evaluation/.cache/torch/hub/` へ取得します。

既定では単方向を `+4` / `-4` / `+12` 半音、往復を `+4` / `+12` 半音で評価します。F0 は両端 100 ms を除き、原音の 60–650 Hz の有声フレームを採点します。往復は復路でピッチとフォルマントの符号を反転し、各パスで宣言遅延を除去したうえで両端 100 ms を除いて採点します。LSD は周期 Hann 2048 点・ホップ 480 の有音フレーム、PESQ は 16 kHz の WB、STOI は 48 kHz の入力で評価します。

### フォルマントシフトの評価

`--measure-formants` を付けると、F1–F3 を採点し、単方向・往復ともピッチ 0 半音の条件を追加します。次の例ではピッチ 0 の行で独立した +3 半音のフォルマントシフトを確認でき、ほかの行ではピッチ変換との併用時の精度を比較できます。フォルマントを維持する精度を測る場合は `--formant-shift 0`（既定）で実行し、ピッチ変換ありの行（`+4` / `-4` / `+12`）を確認してください。無変換の対照には、中立バイパスを持つ方式でのピッチ 0・フォルマント 0 や、`stft-asym` で `--dsp-args --formant off` を指定したときのピッチ 0 を使えます。

```sh
python -X utf8 evaluation/scripts/evaluate.py phase-locked --measure-formants --formant-shift 3 --output evaluation/out/formant-plus3 --dsp-args --formant preserve --analysis-window 2048 --synthesis-window 512
python -X utf8 evaluation/scripts/report.py evaluation/out/formant-plus3 --output evaluation/out/formant-plus3-report.md
```

両端 100 ms を除いた原音 60–650 Hz の有声フレームのうち、出力も有声かつ [Praat Burg](https://praat.org/manual/Sound__To_Formant__burg____.html) で対応する帯域を推定できた時刻を集計します。観測値は `12 × log₂(出力 Hz / 原音 Hz)` 半音です。単方向の目標は指定したシフト量、往復の目標は 0 半音です。レポートでは観測平均（半音）、目標との差の RMSE（cent）、計測数（対応フレーム数／原音での検出数）を確認できます。推定精度は話者や母音に依存するため、計測数と試聴も合わせて確認してください。ピッチ 0 の音声は試聴票の `--shift 0` で選べます。

推定上限は原音・単方向・往復で共通です。既定は 6000 Hz、`--formant-ceiling` で 200〜24,000 Hz の範囲に設定できます。大きな変換で共鳴が上限をまたぐと帯域番号がずれることがあるため、特に ±12 半音では計測値だけで判断しないでください。上限を調整する場合も、比較する実行は同じ上限で取り直してください。

## 3. 再現確認

同じ条件で別ディレクトリに再実行し、`compare.py` で結果の一致を確認します（処理時間は比較対象外）。

```sh
python -X utf8 evaluation/scripts/evaluate.py phase-locked --output evaluation/out/phase-locked-repeat --utmos --dsp-args --formant preserve --analysis-window 2048 --synthesis-window 512
python -X utf8 evaluation/scripts/compare.py evaluation/out/phase-locked evaluation/out/phase-locked-repeat
```

## 4. 定性的評価（試聴票の生成と採点）

単方向 WAV からブラインド試聴票を作成します。`--shift` は複数回指定でき、省略すると `+4` / `-4` / `+12` の 3 条件を対象にします（`--measure-formants` 実行のピッチ `0` を含める場合は `--shift 0` を明示してください）。A/B 比較（`--candidate`）には同じコーパス・同じ `--formant-shift` の実行を指定します。

```sh
# 単独評価の試聴票
python -X utf8 evaluation/scripts/listening.py evaluation/out/phase-locked --shift 4 --output evaluation/out/listening-plus4

# A/B 比較の試聴票
python -X utf8 evaluation/scripts/listening.py evaluation/out/phase-locked --candidate evaluation/out/candidate --shift 4 --output evaluation/out/listening-ab-plus4
```

1. 生成された `試聴票.md` の順に試聴して採点します（確定まで `key.json` は開かない）。
2. 採点確定後に `key.json` を開票し、固定コーパスの場合は [MANIFEST.md](MANIFEST.md) の選定理由と照合します。

## 主な出力ファイル

| パス | 内容 |
|---|---|
| `inputs/<ID>.wav` | 評価に使用した原音 |
| `single/+4\|-4\|+12/<ID>/` | 原音コピーと単方向変換後 WAV（`--measure-formants` 時は `+0` も出力） |
| `roundtrip/+4\|+12/<ID>/` | 1 パス目出力コピーと往復変換後 WAV（`--measure-formants` 時は `+0` も出力） |
| `control/` | 160 Hz 倍音列の変換結果 |
| `probe_*.csv` | ブロックごとの処理時間とインパルス位置 |
| `results.json` | 発話別集計と実行環境メタデータ |

出力 ID は固定コーパスでは WAV 名の拡張子を除いた部分、別のコーパスではファイル名順の 4 桁連番（`0001` など）です。
