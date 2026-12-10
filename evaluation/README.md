# ピッチシフターのオフライン評価手順

- **対象**: 単方向変換のピッチ精度（F0）・予測音質（UTMOS）、往復変換の復元度（LSD / PESQ / STOI / SNR / SI-SDR）、フォルマントシフト精度（F1–F3、オプション）、合成倍音列での F0 検証（下げ方向 `-4` を含む回帰確認）、処理時間、インパルスによる遅延測定
- **想定ユースケース（固定コーパス）**: 固定コーパス（松風データセット）はボイチェン向け発声を行わない通常の男性朗読音声であり、**地声をそのまま入力するボイチェン初心者相当（男声→女声）**での基礎品質と耐破綻性を評価します。既定の評価条件は [声作り・エフェクト設定ガイド](../docs/voice-and-effects.md) の推奨範囲（ピッチ `+7.0〜+10.0`・フォルマント `+3.0〜+5.0`）の下限・上限と `+12` 半音ベースで構成します。
- **対象外**: MCD、スイープ、実機の往復遅延、会話しながらのモニタリング（別試験で実施）。0 半音のニュートラル透過性・遅延は単体テスト（`cargo test`）で検証します。裏声・ミックスボイス・ささやき・笑い声などの発声や、女声→男声など下げ方向の実音声品質は固定コーパスの対象外とし、必要時は `--corpus-dir` で別コーパスを用いて評価します。

## 前提と環境準備

- **前提**: Git、`mise`、および `cargo` / `rustc` が利用可能であること。Rust のバージョンはリポジトリルートの [mise.toml](../mise.toml) の指定に従います（未導入の場合はルートで `mise trust`・`mise install` を実行してください）。
- **環境準備**: [evaluation/mise.toml](mise.toml) は評価用 Python / `uv` のバージョン固定と仮想環境（`evaluation/.venv`）のセットアップ専用です。評価や集計を実行する mise タスクは置かず、常に `evaluation/scripts/*.py` を直接 Python で実行します。

```sh
# ルートの Rust ツールチェーンが未導入の場合
mise trust
mise install

# 初回セットアップ: 評価用 Python / uv の導入と evaluation/.venv の作成
mise -C evaluation trust
mise -C evaluation install
mise -C evaluation run setup

# 任意: 追加指標の導入（いずれも setup 実行後）
mise -C evaluation run setup:utmos  # UTMOS 用の CPU 版 PyTorch 群
mise -C evaluation run setup:pesq   # PESQ（ビルドに C コンパイラが必要）
```

各スクリプトはリポジトリルートで仮想環境（`evaluation/.venv`）を有効化して実行します。有効化する代わりに、例の `python` を Windows（PowerShell）では `./evaluation/.venv/Scripts/python.exe`（コマンドプロンプトでは `evaluation\.venv\Scripts\python.exe`）、POSIX シェルでは `./evaluation/.venv/bin/python` に置き換えて実行できます。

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
python -X utf8 evaluation/scripts/listening.py evaluation/out/custom --corpus-dir evaluation/source/my-corpus --scenario p7f3 --output evaluation/out/custom-listening
```

評価結果にはファイル名と各 WAV の SHA-256 から求めた入力一覧のハッシュを記録します。再現比較や試聴票の生成には同じ名前・同じ内容の WAV を使ってください。

## 2. 評価実行とレポート生成

第 1 引数にアルゴリズム名（`--pitch-algorithm` のキー）を指定し、出力ディレクトリとレポート Markdown には新規パスを指定します。追加の DSP フラグは `--dsp-args` の後ろ（コマンド末尾）に渡します（`--pitch`・`--pitch-algorithm`・`--formant-shift` は `--dsp-args` には渡せず、評価シナリオ側で制御します）。

評価用バイナリ `mofu-eval`（レンダリングと計測を兼ねる単一バイナリ）は既定で `evaluation/out/tools` に共有されます。再ビルドの要否は Git の `HEAD`、ソース指紋（`HEAD` に対する全追跡ファイルの差分、および `src`・`vendor`・`.cargo`・`build.rs`・`evaluation/scripts` 配下の未追跡ファイル）、`Cargo.lock`、`rustc` バージョンの 4 項目の一致で判定され、これらが変わらない限り再利用します。ビルド中や評価実行中にこれら 4 項目（`HEAD` の移動・ソース指紋・`Cargo.lock`・`rustc`）のいずれかが変化した場合は、結果の再現性を保つため実行を中断します（変更後に再実行すると自動で再ビルドされます）。並列評価も同じ `--tools-dir` を共有してください（アルゴリズムごとに `CARGO_TARGET_DIR` を分ける必要はありません）。先に一度だけ用意する場合は `--prepare-tools`（最新なら再利用）、強制再ビルドは `--rebuild-tools` です。

```sh
# 任意: 共有ツールを先に用意
python -X utf8 evaluation/scripts/evaluate.py --prepare-tools

python -X utf8 evaluation/scripts/evaluate.py phase-locked --output evaluation/out/phase-locked --dsp-args --formant preserve --analysis-window 2048 --synthesis-window 512
# UTMOS も計測する場合（要 setup:utmos）は --utmos を追加
# python -X utf8 evaluation/scripts/evaluate.py phase-locked --output evaluation/out/phase-locked --utmos --dsp-args --formant preserve --analysis-window 2048 --synthesis-window 512
python -X utf8 evaluation/scripts/report.py evaluation/out/phase-locked --output evaluation/out/phase-locked-report.md
```

- 実行途中でエラーが出た場合は途中出力を使わず、新規出力パスで再実行してください。
- UTMOS は `--utmos` 指定時のみ実行されます（既定ではスキップ）。事前に `mise -C evaluation run setup:utmos` が必要で、初回実行時はネットワーク接続によりモデル重みと `torch.hub` リポジトリを `evaluation/.cache/torch/hub/` へ取得します。
- レポートの「欠測・生データ」および `results.json` の `optional_status` に記録されるのは、`--utmos` 省略による UTMOS スキップと、`pesq` パッケージ未導入による PESQ スキップのみです。`--utmos` 指定時の未導入・ダウンロード／SHA-256 検証／`torch.hub` 読み込み失敗・非有限スコア、導入済みだが破損した `pesq` のインポート失敗、および発話ごとの PESQ / STOI 採点失敗はいずれも欠測扱いにせず即座にエラー終了します。

既定では、固定コーパス（男性地声→女声）に対して次の `(ピッチ, フォルマント)` シナリオを単方向・往復とも評価します（下げ方向 `-4` 半音のアルゴリズム回帰は `control/` の 160 Hz 合成倍音列で確認します）。

| シナリオ ID | ピッチ（半音） | フォルマント（半音） | 位置づけ |
|---|---:|---:|---|
| `p7f3` | `+7` | `+3` | [声作り・エフェクト設定ガイド](../docs/voice-and-effects.md) 推奨範囲の**下限** |
| `p10f5` | `+10` | `+5` | 同ガイド推奨範囲の**上限**（高シフト・フォルマント上限の境界確認） |
| `p12f4` | `+12` | `+4` | 初心者向け `+12` 半音ベースの実用・極限確認 |
| `p12f0` | `+12` | `0` | フォルマント無移動の対照（ピッチ単体劣化とフォルマント移動劣化の切り分け） |

各指標の計算条件と読み方は次のとおりです。

- **単方向 F0**: 両端 100 ms を除き、原音の 60–650 Hz の有声フレームを採点します（Praat 探索上限 1400 Hz により `+12` 半音までカバー）。
- **往復変換の共通前処理**: 復路でピッチとフォルマントの符号を反転し、各パスで宣言遅延を除去したうえで両端 100 ms を除いて採点します。
- **LSD**: 周期 Hann 2048 点（窓 `w`）・ホップ 480 サンプルで分析し、原音フレームの RMS が最大フレーム RMS の 1%（−40 dB）以上となる有音フレームのみを対象にします。各フレームの片側振幅スペクトルを `A = |rfft(frame · w)| × (2 / Σw)`（DC 成分と Nyquist 成分はさらに `0.5` 倍）とし、対数振幅 `L = 20 × log₁₀(max(A, 1e-4))`（上記スケーリング後に −80 dB で下限クリップ）へ変換します。フレームごとに周波数ビン方向の dB 差の二乗平均平方根（`sqrt(mean((L_ref − L_out)²))`）を求め、有音フレーム全体で平均した値を全帯域および 0–8 kHz（`f ≤ 8000 Hz`）で算出します。`+7〜+12` 半音の往復では高域がナイキスト周波数（24 kHz）を跨いで復元できないため、**0–8 kHz（`lsd_to_8khz_db`）を主指標**として参照してください。
- **SNR / SI-SDR**: 原音 `ref`・往復出力 `out` に対し、`SNR = 10 × log₁₀(Σ ref² / Σ (ref − out)²)` で算出します。`SI-SDR` は平均を差し引いた `r = ref − mean(ref)`・`y = out − mean(out)` から射影 `s_target = ((r · y) / ‖r‖²) r` を求め、`10 × log₁₀(‖s_target‖² / ‖y − s_target‖²)` で算出します（`‖r‖² = 0` または `r · y = 0` のときは欠測）。`SNR`・`SI-SDR` とも、`log₁₀(0)` を防ぐため各エネルギー項に倍精度の最小正正規化数（`np.finfo(float).tiny`）の下限を適用します。位相変化に敏感なため、異方式間の優劣判定ではなく**同一方式内の回帰確認の参考値**として扱ってください。
- **PESQ / STOI**: PESQ は 48 kHz から 16 kHz へダウンサンプリングした WB モード（`setup:pesq` 導入時のみ）、STOI は 48 kHz の入力で評価します。
- **UTMOS**: 加工劣化の大まかな検知用補助指標として扱い、声質設計の優劣や最終判断はブラインド試聴で行ってください。

### フォルマントシフトの評価

`--measure-formants` を付けると、F1–F3 を採点し、ピッチ 0 半音でフォルマントのみを動かす検証条件（例: `(0, +3)` / `(0, +5)`）を追加します。`+7〜+12` 半音のシナリオでは倍音間隔が広がって推定が不安定になりやすいため、**フォルマント移動量の定量検証はピッチ 0 の行を主とし**、実用シナリオ（`p7f3` / `p10f5` / `p12f4`）の品質は試聴と合わせて判断してください。フォルマント保持の精度は `p12f0` で確認できます。無変換の対照には、中立バイパスを持つ方式でのピッチ 0・フォルマント 0 や、`stft-asym` で `--dsp-args --formant off` を指定したときのピッチ 0 を使えます。

```sh
python -X utf8 evaluation/scripts/evaluate.py phase-locked --measure-formants --output evaluation/out/formant-check --dsp-args --formant preserve --analysis-window 2048 --synthesis-window 512
python -X utf8 evaluation/scripts/report.py evaluation/out/formant-check --output evaluation/out/formant-check-report.md
```

両端 100 ms を除いた原音 60–650 Hz の有声フレームのうち、出力も有声かつ [Praat Burg](https://praat.org/manual/Sound__To_Formant__burg____.html) で対応する帯域を推定できた時刻を集計します。観測値は `12 × log₂(出力 Hz / 原音 Hz)` 半音です。単方向の目標は指定したシフト量、往復の目標は 0 半音です。レポートでは観測平均（半音）、目標との差の RMSE（cent）、計測数（対応フレーム数／原音での検出数）を確認できます。推定精度は話者や母音に依存するため、計測数と試聴も合わせて確認してください。ピッチ 0 の音声は試聴票の `--scenario` で明示指定して選べます。

推定上限は原音・単方向・往復で共通です。既定は 6000 Hz、`--formant-ceiling` で 200〜24,000 Hz の範囲に設定できます。大きな変換で共鳴が上限をまたぐと帯域番号がずれることがあるため、特に `+10`・`+12` 半音では計測値だけで判断しないでください。上限を調整する場合も、比較する実行は同じ上限で取り直してください。

## 3. 再現確認

同じ条件で別ディレクトリに再実行し、`compare.py` で結果の一致を確認します（処理時間は比較対象外）。

```sh
python -X utf8 evaluation/scripts/evaluate.py phase-locked --output evaluation/out/phase-locked-repeat --dsp-args --formant preserve --analysis-window 2048 --synthesis-window 512
python -X utf8 evaluation/scripts/compare.py evaluation/out/phase-locked evaluation/out/phase-locked-repeat
```

## 4. 定性的評価（試聴票の生成と採点）

単方向 WAV からブラインド試聴票を作成します。`--scenario` は複数回指定でき、省略すると既定の 4 シナリオ（`p7f3` / `p10f5` / `p12f4` / `p12f0`）を対象にします（`--measure-formants` 実行のピッチ `0` シナリオを含める場合は明示してください）。A/B 比較（`--candidate`）には同じコーパス・同じシナリオセットの実行を指定します。

```sh
# 単独評価の試聴票
python -X utf8 evaluation/scripts/listening.py evaluation/out/phase-locked --scenario p7f3 --scenario p10f5 --output evaluation/out/listening-recommended

# A/B 比較の試聴票（+12 ベース実用条件）
python -X utf8 evaluation/scripts/listening.py evaluation/out/phase-locked --candidate evaluation/out/candidate --scenario p12f4 --output evaluation/out/listening-ab-p12f4
```

A/B 比較では、出力先の `player/index.html` をブラウザで開きます。A と B を試聴し、「A」「B」「差がわからない」から選ぶと次の試行に進みます。最後に「結果をコピー」でチャットに貼り付けるか、「JSONを保存」で回答ファイルを共有できます。他の人に試聴を依頼する場合は、WAV を含む `player/` フォルダーをそのまま渡してください。地声そのまま＋高シフト（特に `+12` 半音）による「声質そのものの違和感・好み」ではなく、**DSP 起因の劣化（金属音・ガビつき・サ行／シャ行などの歯擦音崩れ・母音のゆらぎ・有声／無声の接続不良）の少なさ**を基準に採点してください。

単独評価や自然さを個別に採点する場合は、`試聴票.md` を使います（確定まで `key.json` は開かない）。回答確定後は `key.json` の `trials` で、試行ごとの A/B と評価設定の対応を確認できます。固定コーパスでは [MANIFEST.md](MANIFEST.md) の選定理由と照合できます。

## 主な出力ファイル

| パス | 内容 |
|---|---|
| `inputs/<ID>.wav` | 評価に使用した原音 |
| `single/<scenario>/<ID>/` | 原音コピーと単方向変換後 WAV（既定: `p7f3` / `p10f5` / `p12f4` / `p12f0`、`--measure-formants` 時はピッチ `0` シナリオも出力） |
| `roundtrip/<scenario>/<ID>/` | 1 パス目出力コピーと往復変換後 WAV（既定: `p7f3` / `p10f5` / `p12f4` / `p12f0`、`--measure-formants` 時はピッチ `0` シナリオも出力） |
| `control/` | 160 Hz 倍音列の変換結果（`-4` 半音を含む上げ下げの回帰検証） |
| `probe_*.csv` | ブロックごとの処理時間とインパルス位置 |
| `results.json` | 発話別集計と実行環境メタデータ |

出力 ID は固定コーパスでは WAV 名の拡張子を除いた部分、別のコーパスではファイル名順の 4 桁連番（`0001` など）です。
