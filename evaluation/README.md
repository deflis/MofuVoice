# ピッチシフターのオフライン評価手順

定量性能検証ガイド §4 の回帰評価用ドキュメントです。

- **評価内容**: 単方向変換のピッチ精度・予測音質、往復変換の復元度、合成倍音列での F0 検証、インパルスでの遅延測定
- **基準実行**: 48 kHz / `phase-locked`（比較時は DSP 設定・入力ハッシュ・評価依存・集計方式を固定）
- **対象外**: F1–F3、MCD、スイープ、実機の往復遅延、会話しながらのモニタリング（別試験で実施）

## ワークフロー

リポジトリルートで PowerShell から実行します。

```powershell
$evalPy = './evaluation/.venv/Scripts/python.exe'
```

### 1. 固定コーパスの準備

[MANIFEST.md](MANIFEST.md) の配布フォルダーから ZIP 3 本（ITA・MANA・声優統計コーパス、各 4 本・計 12 本の松風音声）を取得し、表の相対パスどおりに `evaluation/source/matsukaze_voice_data/` へ配置します。ZIP は展開不要です。展開済み音源を使う場合は `--source`（または環境変数 `MATSUKAZE_VOICE_DATA`）でパスを指定します。

```powershell
# 配布 ZIP から固定 WAV を生成・検証
& $evalPy -X utf8 evaluation/scripts/corpus.py --archives --source evaluation/source/matsukaze_voice_data

# キャッシュ済み WAV（evaluation/corpus/）の検証のみ
& $evalPy -X utf8 evaluation/scripts/corpus.py

# 展開済み音源から不足分を再作成し、元データとの一致を確認
& $evalPy -X utf8 evaluation/scripts/corpus.py --source 'C:/path/to/matsukaze_voice_data' --check-source
```

- 変換済み WAV は `evaluation/corpus/` に保存され、実行ごとにフォーマット・フレーム長・SHA-256 を検証します。
- ハッシュ不一致が出た場合は、元音源と依存バージョンを確認のうえ、該当 WAV を退避して再作成してください。

### 2. 評価実行とレポート生成

出力ディレクトリとレポート Markdown には新規パスを指定します。追加の DSP フラグは `--dsp-args` の後ろ（コマンド末尾）に渡します。

```powershell
$run = 'evaluation/out/phase-locked'
& $evalPy -X utf8 evaluation/scripts/evaluate.py phase-locked --output $run --utmos --dsp-args --formant preserve --analysis-window 2048 --synthesis-window 512
& $evalPy -X utf8 evaluation/scripts/report.py $run --output evaluation/out/phase-locked-report.md
```

### 3. 再現確認

同じソース・MANIFEST・依存・DSP オプションで別ディレクトリに再実行し、`compare.py` で一致を確認します。

```powershell
$repeat = 'evaluation/out/phase-locked-repeat'
& $evalPy -X utf8 evaluation/scripts/evaluate.py phase-locked --output $repeat --utmos --dsp-args --formant preserve --analysis-window 2048 --synthesis-window 512
& $evalPy -X utf8 evaluation/scripts/compare.py $run $repeat
```

- **一致チェック対象**: フレーム数、有声フレーム数、出力長、宣言遅延、インパルス位置、オプション指標の計測有無
- **絶対許容差**: F0 RMSE `0.01 cent` / LSD・SDR 系 `0.001 dB` / UTMOS・STOI・PESQ `0.001`
- **対象外**: 処理時間（mean / p99）は負荷や電源設定で変動するため除外

### 4. 定性的評価（試聴票の生成）

単方向 WAV からブラインド試聴票を作成します。`--shift` を省略すると 3 条件（`+4` / `-4` / `+12`）すべてを対象にします。

```powershell
$baseline = 'evaluation/out/phase-locked'

# 単一条件の試聴票
& $evalPy -X utf8 evaluation/scripts/listening.py $baseline --shift 4 --output evaluation/out/listening-plus4

# A/B 比較の試聴票
$candidate = 'evaluation/out/candidate'
& $evalPy -X utf8 evaluation/scripts/listening.py $baseline --candidate $candidate --shift 4 --output evaluation/out/listening-ab-plus4
```

- シード（既定 `427`）で試行順と A/B 割当を固定し、試聴用コピーのみ音量を正規化します（ピーク超過時は組単位で共通減衰）。
- `試聴票.md` の順に採点し、確定まで `key.json` は開かないでください。
- 自然さ（1–5）と A/B の好み（A / B / 同等）に加え、摩擦・破裂の明瞭さ、有声無声の接続、金属音、母音のゆらぎを時刻つきで記録し、開票後に MANIFEST の注目箇所と照合します。

## 指標と読み方

| 指標 | 内容 |
|---|---|
| **F0** | 48 kHz の Praat 自己相関（Parselmouth、10 ms 間隔、60–650 Hz）。両端 100 ms を除き `1200*log2(F0out/F0in) - 100*shift` から RMSE・偏り・有声捕捉率・±100 cent 内率・オクターブ近傍（1100–1300 cent）・出力のみ有声率・full scale 数を算出。 |
| **UTMOS** | 原音と 3 条件の変換済み WAV を発話ごとに採点（モデル内で 16 kHz 変換）。条件別平均と原音差の平均を記録。 |
| **Round-trip LSD** | `+4→-4` と `+12→-12`。両端 100 ms を除き、周期 Hann 2048・ホップ 480 で有音フレーム（最大 RMS から −40 dB 以内）の対数振幅差 RMS を時間平均（全帯域と 8 kHz 以下を併記）。 |
| **PESQ / STOI / SDR** | 往復出力と原音の両端 100 ms を除いて算出。PESQ は 16 kHz WB（SciPy 1/3）、STOI は 48 kHz。SDR と SI-SDR も併記。 |
| **処理時間** | 128 / 512 サンプルの各ブロックサイズで各発話を 3 周測定（I/O・初期化・採点除外）。平均・p99・最大・RTF・時間超過数を記録。 |
| **遅延** | 宣言遅延と未トリム出力のインパルス絶対ピーク位置の差、およびピーク比 −60 dB の最初の検出位置を記録。 |

### 比較と欠測のルール

- **合成ガード**: 160 Hz 倍音列で自己比較ゼロ誤差を確認し、DSP と独立に合成した目標 F0 で両有声率 95% 以上・RMSE 5 cent 以下を検証します。
- **比較の順序**: 全体値とコーパス別表を併読し、F0 RMSE は有声捕捉率とセットで確認します。往復変換では誤差が相殺されうるため単方向の結果も併用し、音質・F0 が同等の条件同士で処理時間を比べます。
- **遅延の記録**: DSP 遅延・デバイスバッファ・ドライバ報告値・実測の入出力遅延は混同せず個別に記録します。
- **失敗・欠測時**: Cargo・レンダラー・コア指標が失敗した場合は途中出力を比較に使わず、新規出力パスで再実行します。オプション指標（PESQ / STOI / UTMOS）のエラーはレポートの「欠測・生データ」と `optional_status` を確認し、UTMOS 不可時は単方向 WAV の試聴で代替します。

## 出力構成とキャッシュ

| パス | 内容 |
|---|---|
| `single/+4\|-4\|+12/<WAV stem>/` | 原音コピーと単方向変換後 WAV（先頭の宣言遅延を除去済み） |
| `roundtrip/+4\|+12/<WAV stem>/` | 1 パス目出力コピーと往復変換後 WAV（位置補正・音量合わせなし） |
| `control/` | 160 Hz 倍音列の変換結果 |
| `probe_*.csv` | ブロックごとの処理時間とインパルス位置 |
| `results.json` | 発話別集計と実行環境メタデータ |
| `evaluation/.cache/torch/` | 初回実行時に取得した UTMOS22 Strong（SpeechMOS 固定コミット・配布重み、SHA-256 照合済み） |

配布物・キャッシュ・生成 WAV・結果・試聴票・仮想環境は [evaluation/.gitignore](.gitignore) の管理下に置き、ルートの `.gitignore` には評価用の規則を追加しません。
