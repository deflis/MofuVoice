# ピッチシフターのオフライン評価手順

- **対象**: 単方向変換のピッチ精度（F0）・予測音質（UTMOS）、往復変換の復元度（LSD / PESQ / STOI / SDR）、合成倍音列での F0 検証、処理時間、インパルスによる遅延測定
- **対象外**: MCD、スイープ、実機の往復遅延、会話しながらのモニタリング（別試験で実施）

リポジトリルートで評価用の仮想環境（`evaluation/.venv`）を有効化して実行します。
環境の準備は [mise の評価タスク](mise.toml) の `setup`、追加指標は `setup:utmos` と `setup:pesq` で行えます（`mise -C evaluation run <タスク名>`）。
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
# 変換が必要なときは FFmpeg などで WAV を用意
mkdir -p evaluation/source/my-corpus
ffmpeg -i utterance.flac -ac 1 -ar 48000 -c:a pcm_s16le evaluation/source/my-corpus/utterance.wav
python -X utf8 evaluation/scripts/evaluate.py phase-locked --corpus-dir evaluation/source/my-corpus --output evaluation/out/custom
python -X utf8 evaluation/scripts/report.py evaluation/out/custom --output evaluation/out/custom-report.md
python -X utf8 evaluation/scripts/listening.py evaluation/out/custom --corpus-dir evaluation/source/my-corpus --shift 4 --output evaluation/out/custom-listening
```

評価結果にはファイル名と各 WAV の SHA-256 から求めた入力一覧のハッシュを記録します。再現比較と A/B 試聴には同じ名前・同じ内容の WAV を使ってください。

## 2. 評価実行とレポート生成

出力ディレクトリとレポート Markdown には新規パスを指定します。追加の DSP フラグは `--dsp-args` の後ろ（コマンド末尾）に渡します。

```sh
python -X utf8 evaluation/scripts/evaluate.py phase-locked --output evaluation/out/phase-locked --utmos --dsp-args --formant preserve --analysis-window 2048 --synthesis-window 512
python -X utf8 evaluation/scripts/report.py evaluation/out/phase-locked --output evaluation/out/phase-locked-report.md
```

- 実行途中でエラーが出た場合は途中出力を使わず、新規出力パスで再実行してください。
- オプション指標（PESQ / STOI / UTMOS）の欠測は、レポートの「欠測・生データ」または `results.json` の `optional_status` で確認できます。

F0 は両端 100 ms を除き、原音の 60–650 Hz の有声フレームを採点します。往復は復路でピッチとフォルマントの符号を反転し、各パスで宣言遅延を除去します。LSD は両端 100 ms を除き、周期 Hann 2048 点・ホップ 480 で測ります。PESQ は 16 kHz の WB、STOI は 48 kHz の入力で評価します。

### フォルマントシフトの評価

`--measure-formants` を付けると、F1–F3 を採点し、ピッチ 0 半音の条件を追加します。次の例ではピッチ 0 の行で独立した +3 半音のフォルマントシフトを確認でき、ほかの行ではピッチ変換との併用時の精度を比較できます。フォルマントを維持する精度を測る場合は `--formant-shift 0` を指定してください。

```sh
python -X utf8 evaluation/scripts/evaluate.py phase-locked --measure-formants --formant-shift 3 --output evaluation/out/formant-plus3 --dsp-args --formant preserve --analysis-window 2048 --synthesis-window 512
python -X utf8 evaluation/scripts/report.py evaluation/out/formant-plus3 --output evaluation/out/formant-plus3.md
```

原音と出力の同じ時刻で、両方が有声かつ [Praat Burg](https://praat.org/manual/Sound__To_Formant__burg____.html) で対応する帯域を推定できたフレームを集計します。観測値は `12 × log₂(出力 Hz / 原音 Hz)` 半音です。単方向の目標は指定したシフト量、往復の目標は 0 半音です。レポートでは平均シフト、目標との差の RMSE、計測できたフレーム数を確認できます。推定精度は話者や母音に依存するため、計測数と試聴も合わせて確認してください。ピッチ 0 の音声は試聴票の `--shift 0` で選べます。

原音と往復の推定上限は既定 5000 Hz で、別の話者には `--formant-ceiling` で調整できます。単方向の推定上限は原音の上限に指定シフトの周波数比を掛けた値です。比較する実行では同じ上限を使ってください。

## 3. 再現確認

同じ条件で別ディレクトリに再実行し、`compare.py` で結果の一致を確認します（処理時間は比較対象外）。

```sh
python -X utf8 evaluation/scripts/evaluate.py phase-locked --output evaluation/out/phase-locked-repeat --utmos --dsp-args --formant preserve --analysis-window 2048 --synthesis-window 512
python -X utf8 evaluation/scripts/compare.py evaluation/out/phase-locked evaluation/out/phase-locked-repeat
```

## 4. 定性的評価（試聴票の生成と採点）

単方向 WAV からブラインド試聴票を作成します。`--shift` を省略すると 3 条件（`+4` / `-4` / `+12`）すべてを対象にします。

```sh
# 単一条件の試聴票
python -X utf8 evaluation/scripts/listening.py evaluation/out/phase-locked --shift 4 --output evaluation/out/listening-plus4

# A/B 比較の試聴票
python -X utf8 evaluation/scripts/listening.py evaluation/out/phase-locked --candidate evaluation/out/candidate --shift 4 --output evaluation/out/listening-ab-plus4
```

1. 生成された `試聴票.md` の順に試聴して採点します（確定まで `key.json` は開かない）。
2. 採点確定後に `key.json` を開票し、[MANIFEST.md](MANIFEST.md) の注目箇所と照合します。

## 主な出力ファイル

| パス | 内容 |
|---|---|
| `inputs/<ID>.wav` | 評価に使用した原音 |
| `single/+4\|-4\|+12/<ID>/` | 原音コピーと単方向変換後 WAV |
| `roundtrip/+4\|+12/<ID>/` | 1 パス目出力コピーと往復変換後 WAV |
| `control/` | 160 Hz 倍音列の変換結果 |
| `probe_*.csv` | ブロックごとの処理時間とインパルス位置 |
| `results.json` | 発話別集計と実行環境メタデータ |

出力 ID は固定コーパスでは WAV 名の拡張子を除いた部分、別のコーパスではファイル名順の連番です。
