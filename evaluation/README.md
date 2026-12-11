# ピッチシフターのオフライン評価ツール

固定ワークフロー用の専用スクリプトは置かず、WAV と JSON を扱う小さな CLI を組み合わせて評価します。標準シナリオや集計・再現確認の組み立ては [AGENTS.md](AGENTS.md) に従い、エージェントまたは利用者が実行します。

- **プリミティブ**: `corpus.py`（固定コーパス準備）、`mofu-eval`（レンダリング／probe）、`score.py`（客観指標）、任意で `listening.py`（HTML ブラインド試聴の構成例）
- **想定ユースケース（固定コーパス）**: 松風データセットはボイチェン向け発声を行わない通常の男性朗読音声であり、**地声をそのまま入力するボイチェン初心者相当（男声→女声）**での基礎品質と耐破綻性を評価します。
- **対象外**: MCD、スイープ、実機の往復遅延、会話しながらのモニタリング（別試験で実施）。0 半音のニュートラル透過性・遅延は単体テスト（`cargo test`）で検証します。

## 前提と環境準備

- **前提**: Git、`mise`、および `cargo` / `rustc` が利用可能であること。Rust のバージョンはリポジトリルートの [mise.toml](../mise.toml) の指定に従います。
- **環境準備**: [evaluation/mise.toml](mise.toml) は評価用 Python / `uv` のバージョン固定と仮想環境（`evaluation/.venv`）のセットアップ専用です。評価実行用の mise タスクは置きません。

```sh
mise trust
mise install
mise -C evaluation trust
mise -C evaluation install
mise -C evaluation run setup

# 任意
mise -C evaluation run setup:utmos  # UTMOS 用の CPU 版 PyTorch 群
mise -C evaluation run setup:pesq   # PESQ（ビルドに C コンパイラが必要）
```

例の `python` は `./evaluation/.venv/bin/python`（Windows では `evaluation\.venv\Scripts\python.exe`）に置き換えられます。

## 1. 固定コーパスの準備

[MANIFEST.md](MANIFEST.md) の配布フォルダーから ZIP 3 本を取得し、`evaluation/source/matsukaze_voice_data/` へ配置します（ZIP は展開不要）。展開済み音源を使う場合は `--source` または環境変数 `MATSUKAZE_VOICE_DATA` で指定でき、元データとの再変換一致は `--check-source` で確認できます。

```sh
python -X utf8 evaluation/scripts/corpus.py --archives --source evaluation/source/matsukaze_voice_data
python -X utf8 evaluation/scripts/corpus.py
```

別コーパスを使う場合は、48 kHz・mono PCM16 の発話 WAV（11,648 フレーム以上）を用意し、以降のコマンドでパスを直接渡します。

## 2. DSP 実行（mofu-eval）

```sh
cargo build --locked --release --no-default-features --bin mofu-eval

# 単方向レンダリング例（出力ディレクトリは新規。配下に input.wav と processed.wav を生成）
./target/release/mofu-eval render evaluation/corpus/racitation002.wav evaluation/out/render/p7f3/racitation002 \
  7 3 phase-locked --formant preserve --analysis-window 2048 --synthesis-window 512
```

往復は単方向出力の `processed.wav` を入力に、ピッチ／フォルマントの符号を反転して再度 `render` します。下げ方向 `-4` 半音のアルゴリズム回帰は `score.py harmonic` で合成倍音列を用意し、`control/` 相当のパスへレンダリングして確認します。

## 3. 客観指標（score.py）

いずれも 48 kHz mono PCM16 WAV を対象に、標準出力または `--output` へ JSON を書き出します。`--output` は親ディレクトリを作成し、既存ファイルがある場合は処理前に拒否します。ディレクトリを渡すと**直下の `.wav` のみ**を非再帰で列挙し、同名ファイル同士を自動ペアリングします（余剰ファイルはエラー）。ディレクトリ入力の JSON は 1 件でも `{"pairs": [...]}` です（両方とも明示ファイルのときだけ単一オブジェクト）。`mofu-eval render` の出力 `processed.wav` を一括処理する場合は、元 WAV と同じファイル名で 1 ディレクトリへフラットに並べて渡してください。

```sh
# F0
python -X utf8 evaluation/scripts/score.py f0 evaluation/corpus/racitation002.wav \
  evaluation/out/render/p7f3/racitation002/processed.wav --target-pitch 7

# 往復復元度（LSD / SNR / SI-SDR / STOI / PESQ）
python -X utf8 evaluation/scripts/score.py roundtrip evaluation/corpus/racitation002.wav \
  evaluation/out/roundtrip/p7f3/racitation002/processed.wav

# フォルマント
python -X utf8 evaluation/scripts/score.py formants evaluation/corpus/racitation002.wav \
  evaluation/out/render/p0f3/racitation002/processed.wav --target-formant 3

# UTMOS（要 setup:utmos）
python -X utf8 evaluation/scripts/score.py utmos evaluation/out/render/p7f3/racitation002/processed.wav

# probe（処理時間・インパルス遅延。raw_log を含むため --output 指定を推奨）
python -X utf8 evaluation/scripts/score.py probe --tool ./target/release/mofu-eval --block 128 \
  --wavs evaluation/corpus --output evaluation/out/probe_p7f3_128.json \
  -- --pitch-algorithm phase-locked --pitch 7 --formant-shift 3

# 合成倍音列
python -X utf8 evaluation/scripts/score.py harmonic evaluation/out/harmonic_160hz.wav
```

### 標準シナリオ

| シナリオ ID | ピッチ（半音） | フォルマント（半音） | 位置づけ |
|---|---:|---:|---|
| `p7f3` | `+7` | `+3` | [声作り・エフェクト設定ガイド](../docs/voice-and-effects.md) 推奨範囲の下限 |
| `p10f5` | `+10` | `+5` | 同ガイド推奨範囲の上限 |
| `p12f4` | `+12` | `+4` | `+12` 半音ベースの実用・極限確認 |
| `p12f0` | `+12` | `0` | フォルマント無移動の対照 |
| `p0f3` / `p0f5` | `0` | `+3` / `+5` | フォルマント移動量の定量（任意） |
| `m4f0` | `-4` | `0` | 合成倍音列での下げ方向回帰 |

### 指標の計算条件

- **単方向 F0**: 両端 100 ms を除き、原音の 60–650 Hz の有声フレームを採点します（Praat 探索上限 1400 Hz）。
- **往復変換**: 各パスで宣言遅延を除去したうえで両端 100 ms を除いて採点します。
- **LSD**: 周期 Hann 2048 点（窓 `w`）・ホップ 480 サンプルで分析し、有音フレーム（原音フレーム RMS が最大フレーム RMS の 1%／−40 dB 以上）のみを対象にします。片側振幅スペクトル `A = |rfft(frame · w)| × (2 / Σw)`（DC / Nyquist はさらに `0.5` 倍）を対数振幅 `L = 20 × log₁₀(max(A, 1e-4))`（−80 dB で下限クリップ）へ変換し、フレームごとの dB 差 RMSE を全帯域と 0–8 kHz（`f ≤ 8000 Hz`）で平均します。高シフト往復では **`lsd_to_8khz_db` を主指標**とします。
- **SNR / SI-SDR**: 原音 `ref`・往復出力 `out` に対し、`SNR = 10 × log₁₀(Σ ref² / Σ (ref − out)²)` で算出します。`SI-SDR` は平均除去後の `r = ref − mean(ref)`・`y = out − mean(out)` から射影 `s_target = ((r · y) / ‖r‖²) r` を求め、`10 × log₁₀(‖s_target‖² / ‖y − s_target‖²)` で算出します（`‖r‖² = 0` または `r · y = 0` のときは欠測）。`SNR`・`SI-SDR` とも `log₁₀(0)` を防ぐため各エネルギー項に `np.finfo(float).tiny` の下限を適用します。同一方式内の回帰参考値として扱います。
- **PESQ / STOI**: PESQ は 48 kHz から 16 kHz へダウンサンプリングした WB モード（`setup:pesq` 導入時のみ）、STOI は 48 kHz の入力で評価します。
- **UTMOS**: 加工劣化の補助指標。最終的な主観判断は DSP 劣化基準の試聴で行います。
- **フォルマント**: 両端 100 ms を除いた原音 60–650 Hz の有声フレームのうち、出力も有声かつ [Praat Burg](https://praat.org/manual/Sound__To_Formant__burg____.html) で対応帯域を推定できた時刻を集計します。上限既定は 6000 Hz（`--ceiling` で 200〜24,000 Hz）。観測値は `1200 × log₂(出力 Hz / 原音 Hz)` の **cent 単位**（`mean_shift_cents` / `rmse_cents`）で出力されます。

### 再現確認（任意）

再現確認が必要な場合は、同じ条件で別ディレクトリに再実行し、出力 WAV を `sha256sum` / `diff` で比較するか、`score.py` 出力 JSON からパスや処理時間（`probe` の計測時間・`raw_log`）を `jq` 等で除いてスコアを比較してください。

## 4. HTML ブラインド試聴の構成例（任意）

必須手順ではありません。必要時の構成例として、任意の WAV／ディレクトリ（直下の `.wav` を非再帰で列挙し、A/B 比較および `--ref` はファイル名一致でペアリング）から `player/index.html` を生成できます。`mofu-eval render` の出力をディレクトリ単位で渡す場合は、元 WAV と同じファイル名で 1 ディレクトリへ並べてください。

```sh
# 単独評価（単一 WAV、または元ファイル名でフラットに並べたディレクトリを指定）
python -X utf8 evaluation/scripts/listening.py evaluation/out/flat/p7f3 --ref evaluation/corpus \
  --output evaluation/out/listening-single

# A/B 比較（直下の同名 WAV を自動ペアリング）
python -X utf8 evaluation/scripts/listening.py --a evaluation/out/flat/a --b evaluation/out/flat/b \
  --ref evaluation/corpus --output evaluation/out/listening-ab
```

`player/index.html` をブラウザで開き採点します（単独: 1〜5＋任意メモ、A/B: A／B／差がわからない）。共有時は `player/` のみ渡し、開票用の `key.json` は含めません。採点基準は DSP 起因の劣化（金属音・ガビつき・歯擦音崩れ・母音のゆらぎ・有声／無声の接続不良）の少なさです。
