# ビルド・開発・技術仕様（DEVELOPMENT）

[README に戻る](README.md)

もふボイス（MofuVoice）の開発者・上級者向けリファレンスです。ソースコードからのビルド、開発・テストコマンド、CLI ツール（`mofu-voice-cli`）、設定ファイル形式、および DSP アーキテクチャとアルゴリズム仕様をまとめています。

ピッチシフターのオフライン評価は [evaluation/README.md](evaluation/README.md) を参照してください。

---

## 1. 技術スタックとリポジトリ構成

### 主な技術・依存関係

- **言語 / ツールチェーン**: Rust 2021（`mise.toml` 指定: Rust `1.99.1`、`rustfmt`・`clippy`）
- **GUI**: `gpui-kit` `=0.11.0`（Rust ネイティブ GUI。WebView・Node.js 不要）
- **音声 I/O バックエンド**:
  - `cpal` `0.18`（クロスプラットフォーム: Windows WASAPI / macOS CoreAudio / Linux ALSA。`asio` フィーチャー有効時は Windows で CPAL の ASIO ホストも利用）
  - `asio-sys` `=0.4.0`（Cargo 上は crates.io を参照して Dependabot が upstream を監視。実行時は `[patch.crates-io]` でパッチ済み `vendor/asio-sys` に差し替え、直接 ASIO duplex と CPAL `asio` で共用）
- **ホットキー**: `global-hotkey` `0.7`（`Ctrl+Shift+M` のグローバルミュート。Linux は X11 のみ対応）
- **DSP 実装方針**: ピッチ・フォルマント変換、FFT、EQ、ゲート、コンプレッサー、リミッター、ディエッサー、反響低減、リバーブ、リサンプリングはすべて外部 DSP ライブラリを使わず本リポジトリ内で実装・検証しています。

### バイナリと Cargo フィーチャー

| バイナリ / フィーチャー | 説明 |
| :--- | :--- |
| `MofuVoice`（`src/bin/gui.rs`） | デスクトップ GUI アプリ（`required-features = ["desktop"]`、`default-run`） |
| `mofu-voice-cli`（`src/bin/cli.rs`） | ヘッドレス実行・デバイス検査・計測用 CLI |
| `mofu-eval`（`src/bin/mofu_eval.rs`） | オフライン評価用レンダリング・計測 CLI（`evaluation/scripts/score.py` などと組み合わせて使用） |
| `default` | `["cpal-backend", "asio"]` |
| `cpal-backend` | CPAL 音声バックエンドを有効化 |
| `asio` | Windows 向け直接 ASIO duplex（`src/asio.rs`）と CPAL の ASIO ホスト（`cpal?/asio`）を有効化（`cfg(windows)`） |
| `desktop` | GPUI Kit ベースのデスクトップ GUI を有効化 |
| `desktop-tests` | `desktop` + `gpui-kit/test-support`（GUI ヘッドレス操作テスト用） |

### 主要ソースディレクトリ

```text
src/
├── bin/
│   ├── gui.rs                  # GUI エントリポイント（MofuVoice）
│   ├── cli.rs                  # CLI エントリポイント（mofu-voice-cli）
│   └── mofu_eval.rs            # オフライン評価 CLI エントリポイント（mofu-eval）
├── audio.rs                    # DspChain / AudioProcessor / 11 段階 FILTER_STAGES 定義
├── backend.rs                  # AudioBackend トレイト・バックエンド選択（auto/cpal/asio）
├── asio.rs / cpal_backend.rs   # 各音声バックエンドとバッファリング（audio_queue.rs）
├── cli.rs / filter_settings.rs # CLI 引数パースとバリデーション
├── gui_settings.rs             # settings.ini の読み書き・マージ
├── session.rs / mute.rs        # セッション管理・5 ms フェード付きミュート
├── live_dsp.rs                 # 再生中 DSP 設定適用（prepare/commit・RT セーフな鎖入れ替え）
├── spectrum.rs                 # スクロール型スペクトログラム・RMS/Peak メーター解析
├── pitch.rs / pitch_sync.rs    # ピッチ変換ディスパッチ・窓設定・遅延計算
├── eq.rs / rumble.rs / limiter.rs / gate.rs / dereverb.rs / deesser.rs / compressor.rs / level.rs / reverb.rs
├── dsp/                        # 自前 DSP コア（FFT, biquad, resample, sinc 等）
│   ├── psola/                  # TD-PSOLA / FD-PSOLA / PVSOLA 実装
│   ├── aw_sb_lppsola/          # AW-SB-LPPSOLA 実装
│   └── stft_pitch/             # 非対称 STFT（Path A / Path B / Hybrid / True Envelope）
└── gui/
    ├── model.rs / draft.rs / preferences.rs / hotkey.rs / theme.rs / plots.rs
    ├── locales/en.json         # 英語翻訳辞書（キーが日本語 UI 文言）
    └── windows/                # main / log / spectrum / settings（各機能モジュール分割）
```

---

## 2. ビルド環境の構築とビルド手順

### OS ごとの前提条件

- **Windows（ASIO 対応・標準）**: Windows 10 以降（x64）、Visual Studio C++ Build Tools（MSVC）と Windows SDK、LLVM（`libclang.dll`、`asio-sys` のバインディング生成に必要）。`bindgen` が `libclang.dll` を見つけられない場合は、`LIBCLANG_PATH` に DLL のあるディレクトリを設定してください（例: `$env:LIBCLANG_PATH = "C:\Program Files\LLVM\bin"`）。ASIO を使わない Windows ビルド（LLVM・ASIO SDK 不要）は下の [用途別の Cargo ビルド構成](#用途別の-cargo-ビルド構成) を参照してください。
- **共通**: [mise](https://mise.jdx.dev/)（または Rust `1.99.1` ツールチェーン）
- **macOS**: macOS 15 以降、Xcode Command Line Tools
- **Linux**: X11 または Wayland、Vulkan 対応ドライバ。Ubuntu 系の依存パッケージ例（CI と同一）:
  ```bash
  sudo apt-get update && sudo apt-get install -y \
    libasound2-dev libfontconfig-dev libwayland-dev libxkbcommon-x11-dev \
    libx11-xcb-dev libssl-dev libzstd-dev libvulkan-dev clang cmake
  ```

### 標準セットアップと GUI ビルド

Windows の ASIO 対応ビルドでは、先に MSVC／Windows SDK と LLVM を用意してから次を実行します。`mise install` により Rust ツールチェーンと Steinberg ASIO SDK `2.3.4` が自動取得され、`CPAL_ASIO_DIR` が設定されます（ASIO SDK 自体の再配布は禁止。ASIO なしの Windows ビルドは [用途別の Cargo ビルド構成](#用途別の-cargo-ビルド構成) を参照）。

```powershell
# 1. ツールチェーンと SDK の導入
mise trust
mise install

# 2. GUI リリースビルド（cargo build --release --features desktop --locked --bin MofuVoice）
mise run build
```

生成先:
- Windows: `target/release/MofuVoice.exe`
- macOS / Linux: `target/release/MofuVoice`

### 用途別の Cargo ビルド構成

```powershell
# CLI ツールのみビルド（既定フィーチャー: cpal-backend + asio）
cargo build --release --locked --bin mofu-voice-cli

# ASIO なし（CPAL 専用）GUI ビルド（ASIO SDK 不要）
cargo build --release --locked --no-default-features --features cpal-backend,desktop --bin MofuVoice

# 音声バックエンドを含まない純粋 DSP ライブラリのみ（--lib なしだと CLI バイナリもビルド対象になる）
cargo build --release --locked --no-default-features --lib
```

### パッケージングと CI 配布物

- **Windows パッケージング**（既定の ASIO 有効ビルド）:
  ```powershell
  cargo build --release --features desktop --locked --bin MofuVoice
  bash scripts/package-windows.sh
  ```
  `dist/` に `MofuVoice.exe`、`README.md`（`resources/distribution-readme.md` 由来）、`LICENSE`（MIT）、`LICENSE-GPL-3.0`（ASIO SDK の GPLv3 条件）、`VERSION`、および GitHub Release 用の `MofuVoice_<version>_windows-x64.zip` を配置します。ASIO なしビルドをパッケージする場合は `MOFU_PACKAGE_ASIO=0 bash scripts/package-windows.sh` とし、`LICENSE-GPL-3.0` は同梱しません。
- **macOS パッケージング**:
  ```bash
  cargo build --release --features desktop --locked --bin MofuVoice
  bash scripts/package-macos.sh
  ```
  `dist/` 以下に `MofuVoice_<version>_<arch>.dmg`（中に `README.md`）、`MofuVoice_<version>_<arch>.app.tar.gz`（互換用に `MofuVoice.app.tar.gz` も）、`LICENSE`、`README.md`、`VERSION` を生成し、アドホック署名（`codesign --sign -`）を検証します。
- **GitHub Actions**:
  - **Bump version**（`.github/workflows/bump-version.yml`）: `master` 上で手動実行。`patch` / `minor` / `major` / `exact` で `Cargo.toml`・`Cargo.lock`・`Info.plist` を更新し、`Release vX.Y.Z` を commit して `vX.Y.Z` タグを `git push --atomic` で push したあと、`GITHUB_TOKEN` では後続 workflow が自動起動しないため **Release をそのタグ ref で `workflow_dispatch`** する
  - **Release**（`.github/workflows/release.yml`）:
    - `master` への push および `master` での手動実行: Windows x64 / macOS arm64 パッケージをワークフローアーティファクトとして出力
    - `vX.Y.Z` タグ（push または Bump version からの dispatch）: 同じ成果物を **[GitHub Releases](https://github.com/deflis/MofuVoice/releases)** に公開（タグの `X.Y.Z` は `Cargo.toml` の `version` と一致必須。`-pre` 付きは pre-release。`+build` メタデータだけでは正式版のまま）

#### タグ付きリリース手順

1. Actions の **Bump version** を `master` で実行し、`patch` / `minor` / `major`（または `exact` + バージョン）を選ぶ
2. ワークフローが `Cargo.toml` を更新して `vX.Y.Z` タグを push し、Release をタグ ref で起動する
3. Release ワークフローがビルド後、同名の GitHub Release に次を添付する
   - `MofuVoice_<version>_windows-x64.zip`（`README.md` 同梱）
   - `MofuVoice_<version>_arm64.dmg`（`README.md` 同梱）
   - `MofuVoice_<version>_arm64.app.tar.gz`

タグ push 後に Release の `workflow_dispatch` だけ失敗した場合は、**Bump version を再実行せず**次で復旧する。

```bash
gh workflow run release.yml --ref vX.Y.Z
```

---

## 3. 開発ワークフロー・テスト・ベンチマーク

### 日常タスク（`mise.toml`）

| コマンド | 内容 |
| :--- | :--- |
| `mise run dev` | GUI をデバッグ起動（`cargo run --features desktop --bin MofuVoice`） |
| `mise run fmt` | `cargo fmt` でコード整形 |
| `mise run fmt:check` | フォーマット差分チェック（書き込みなし） |
| `mise run lint` | `--all-features` / `--no-default-features` / `--no-default-features --features cpal-backend` の 3 系統で `clippy --all-targets --locked -- -D warnings` |
| `mise run check` | `fmt:check` + `lint`（CI の Linux `rust` ジョブと同一の品質ゲート） |
| `mise run check:push` | `fmt:check` + `lint:all-features`（`pre-push` 用の高速ゲート。core/cpal 行列は CI 側） |
| `mise run hooks:install` | 初回のみ。`core.hooksPath` を `.githooks` に設定し、`pre-commit` で `mise run fmt:check`、`pre-push` で `mise run check:push`（Rust 関連差分がなければスキップ）を自動実行 |

### テストコマンド

```powershell
# GUI 状態・ヘッドレス操作テスト（実機描画・音声確認とは別に実施）
cargo test --no-default-features --features desktop-tests,cpal-backend --locked --lib gui::

# 全機能テスト
cargo test --all-features --locked

# Windows ASIO バックエンド単体テスト（Windows のみ）
cargo test --no-default-features --features asio --locked --lib asio::

# DSP 品質テスト（リポジトリの検証ルールに従い Release モードで実行）
cargo test --no-default-features --release --locked

# AW-SB-LPPSOLA の 128 フレーム処理時間分布測定（ignored テスト）
cargo test --no-default-features --release --locked --test aw_sb_lppsola_quality aw_block_timing_distribution -- --ignored --nocapture
```

### ベンチマーク（`benches/`）

`spectral`, `window_settings`, `eq`, `gate`, `deesser`, `level`, `pipeline`, `limiter` の 8 本が用意されています（`--no-default-features` でオーディオデバイス不要のまま実行可能）。

```powershell
cargo bench --no-default-features --locked --bench window_settings
cargo bench --no-default-features --locked --bench spectral
cargo bench --no-default-features --locked --bench pipeline
```

---

## 4. CLI ツール（`mofu-voice-cli`）と起動オプション

ヘッドレス環境での音声処理、デバイス一覧取得・検査、パラメータ検証・時間指定実行に使います。対話実行時は `Enter` キーで停止します。

### よく使うコマンド例

```powershell
# 利用可能なデバイス一覧を表示（開かずに列挙）
.\target\release\mofu-voice-cli.exe --list-devices

# デバイスの対応構成・チャンネル・バッファを検査
.\target\release\mofu-voice-cli.exe --backend asio --device "ASIOデバイス名" --inspect --sample-rate 48000 --frames 512

# ASIO でピッチ +8 半音・フォルマント +4 半音を 60 秒実行
.\target\release\mofu-voice-cli.exe --backend asio --device "ASIOデバイス名" --pitch 8 --formant-shift 4 --seconds 60

# CPAL で入力・出力・モニター出力を個別指定し、出力 1,2ch へ送る
.\target\release\mofu-voice-cli.exe --backend cpal --device "マイク名" --output-device "仮想ケーブル名" --preview-device "ヘッドホン名" --input-channel 1 --output-channels 1,2 --pitch 8 --formant-shift 4

# 全オプションのヘルプを表示
.\target\release\mofu-voice-cli.exe --help
```

> [!WARNING]
> GUI バイナリ（`MofuVoice`）も同じ音声・フィルター系オプションを受け取り `settings.ini` へマージします（`--list-devices` / `--inspect` / `--seconds` は CLI 専用）。一時変更ではなく、読み込み元と異なる値は設定保存・設定画面クローズ・終了時に **`settings.ini` へ書き戻されて既存設定を置き換える可能性があります**。

### 主なオプション一覧

#### モード・デバイス・ルーティング

| フラグ | 値・範囲 | 既定値 | 説明 |
| :--- | :--- | :--- | :--- |
| `--help` / `--list-devices` / `--inspect` | フラグ | — | 排他モード。デバイス検査・列挙（CLI 専用） |
| `--backend` | `auto` \| `cpal` \| `asio` | `auto` | `auto` は Windows で登録済み ASIO があれば ASIO、それ以外は CPAL |
| `--device` | デバイス名 | 空（CPAL は OS 既定） | 入力デバイス（ASIO では全二重入出力デバイス。ASIO では必須） |
| `--output-device` | デバイス名 | 空（OS 既定） | 出力デバイス（CPAL 専用） |
| `--preview-device` | デバイス名 | 空（なし） | モニター出力デバイス（CPAL 専用。メイン出力と別デバイスを指定） |
| `--input-channel` | `1..512` | `1` | 入力チャンネル番号（1 始まり） |
| `--output-channels` | カンマ区切り `1..512` | `1` | 出力チャンネル一覧（重複不可、例: `1,2`） |
| `--sample-rate` | `44100` \| `48000` | `48000` | DSP 処理サンプルレート（Hz）。CPAL は対応フォーマット・周期を満たす 8000..192000 Hz（例: 96000 Hz）の機器も自動リサンプリングで利用可 |
| `--frames` | `1..8192` | `512` | 要求バッファサイズ（サンプル） |
| `--seconds` | 正の整数 | なし（Enter で停止） | 指定秒数だけ実行して終了（CLI 専用） |

#### 声の変換（ピッチ・フォルマント）

| フラグ | 値・範囲 | 既定値 | 説明 |
| :--- | :--- | :--- | :--- |
| `--voice` | `on` \| `off` | `on` | 声変換ステージ自体の有効／無効（設定値は保持） |
| `--pitch` | `-12..12` | `0` | ピッチ移動量（半音、小数可） |
| `--formant` | `preserve` \| `off` | `preserve` | フォルマント保持／補正の有効化（TD-PSOLA 系では `preserve` 必須） |
| `--formant-shift` | `-12..12` | `0` | 独立フォルマント移動量（半音。非ゼロ時は原則 `--formant preserve` が必要。`stft-asym` のみ `off` 時も値を保持） |
| `--pitch-algorithm` | `phase-locked` \| `pvsola` \| `pvsola-sync` \| `td-psola` \| `td-psola-resampled` \| `fd-psola` \| `aw-sb-lppsola` \| `stft-asym` | `phase-locked` | ピッチ変換アルゴリズム |
| `--math-precision` | `standard` \| `accurate` | `standard` | ボコーダー位相・フォルマント計算の精度（`stft-asym` は対象外） |
| `--analysis-window` / `--synthesis-window` | 解析: `1024\|2048\|4096\|8192` / 合成: `256\|512\|1024\|2048` | `2048` / `512` | ボコーダー窓長（合成 ≤ 解析） |
| `--psola-pitch-estimator` | `yin` \| `mpm` \| `mpm-fft` \| `nccf` | `yin` | PSOLA の F0 推定方式 |
| `--psola-analysis-window` / `--psola-synthesis-window` | 解析: `1024\|2048\|4096\|8192` / 合成: `256\|512\|1024\|2048` | `2048` / `512` | PSOLA 窓長（合成 ≤ 解析） |
| `--stft-mode` | `a-full` \| `b-limited` \| `b-full` \| `hybrid-b-a` | `a-full` | `stft-asym` の経路選択（起動時固定） |
| `--stft-formant-strength` | `0..1` | `1` | `stft-asym` の True Envelope フォルマント補正強度 |

#### 各種フィルター（すべて既定 `off`）

| ステージ | 主なフラグと範囲（既定値） |
| :--- | :--- |
| **入力EQ / 80 Hz HPF** | `--rumble-filter on\|off`、`--input-eq on\|off`、`--input-eq-mode simple\|pro`、`--input-eq-bandN HZ,DB,Q`（`N=1..16`, `40..16000 Hz`, `-12..12 dB`, `Q 0.2..8`）、`--input-eq-output -18..0` |
| **ピーク保護（リミッター）** | `--limiter on\|off`、`--limiter-ceiling -24..0`（`-1`）、`--limiter-release 1..2000`（`80`） |
| **ノイズゲート** | `--gate on\|off`、`--gate-threshold auto\|-90..0`（`auto`）、`--gate-attack 0.1..2000`（`5`）、`--gate-release 0.1..2000`（`80`） |
| **反響低減** | `--dereverb on\|off`、`--dereverb-amount 0..1`（`0.5`）、`--dereverb-decay 20..2000`（`250`） |
| **ディエッサー** | `--deesser on\|off`、`--deesser-mode simple\|pro`、`--deesser-frequency 2000..12000`（`5000`）、`--deesser-threshold -60..0`（`-24`）、`--deesser-range 0..12`（`6`）、`--deesser-attack 0.1..20`（`0.5`）、`--deesser-release 10..500`（`60`） |
| **変換前コンプレッサー** | `--pre-compressor on\|off`、`--pre-compress-threshold -36..0`（`-12`）、`--pre-compress-ratio 1..20`（`3`）、`--pre-compress-attack 0.1..100`（`5`）、`--pre-compress-release 10..2000`（`150`） |
| **変換前EQ** | `--pre-conversion-eq on\|off`、`--pre-conversion-eq-mode simple\|pro`、`--pre-conversion-eq-bandN HZ,DB,Q`、`--pre-conversion-eq-output -18..0` |
| **変換後EQ** | `--eq on\|off`、`--eq-mode simple\|pro`、`--eq-bandN HZ,DB,Q`、`--eq-output -18..0` |
| **自動音量調整 & 変換後コンプ** | `--auto-level on\|off`、`--level-target -36..-6`（`-20`）、`--level-max-gain 0..18`（`9`）、`--level-floor -90..-30`（`-50`、**`--level-floor < --level-target` 必須**）、`--level-response 100..10000`（`1500`）、`--compressor on\|off`、`--compress-threshold -36..0`（`-12`）、`--compress-ratio 1..20`（`3`）、`--compress-attack 0.1..100`（`5`）、`--compress-release 10..2000`（`150`） |
| **リバーブ** | `--reverb on\|off`、`--reverb-mix 0..1`（`0.15`）、`--reverb-pre-delay 0..200`（`20`）、`--reverb-decay 100..10000`（`1200`） |

### AW-SB-LPPSOLA の CPAL 超低遅延モニタリング構成（開発・試験向け）

`aw-sb-lppsola` の DSP 遅延は固定 **440 サンプル**（48 kHz で約 9.17 ms、44.1 kHz で約 9.98 ms）です。`src/cpal_backend.rs` のコールバック試験でソフトウェア側遅延（DSP + メイン出力キュー）を 10 ms 以内に収める構成例は次の通りです。

```powershell
.\target\release\mofu-voice-cli.exe --backend cpal --sample-rate 48000 --frames 20 --pitch-algorithm aw-sb-lppsola --pitch 3
```

- 同一クロック・ネイティブ 48 kHz で両方向とも固定 20 フレーム周期（約 0.417 ms）に追従できることが前提です。`src/cpal_backend.rs` のコールバック試験ではソフトウェア側遅延 460〜480 サンプル（約 9.58〜10.00 ms）になります（キュー不足時は無音補填で継続）。
- 実測周期は `observed max input/output period`（GUI ログ「観測した最大入力/出力バッファ」）で確認できます。ドライバ・AD/DA・別経路モニターを含む実測往復遅延は実機で計測してください。

---

## 5. 設定ファイル仕様（`settings.ini`）

- **保存先**:
  - Windows / Linux: GUI 実行ファイルと同じディレクトリの `settings.ini`
  - macOS: `~/Library/Application Support/MofuVoice/settings.ini`
- **文字コード・構造**: UTF-8、`[gui]` セクション、現行スキーマは `settings_version=2`（旧 v1 ファイルからの読み込み互換あり）。
- **UI 状態**: 表示言語は `ui_language`（`ja` / `en`）、設定画面の選択ページは `ui_section` に保存されます。
- **保存タイミング**: **「設定を保存」** 押下・設定画面クローズ・アプリ終了時に atomic rename で書き込まれます（GUI 起動引数で `settings.ini` と異なる値をマージした場合も書き戻され得ます）。
- **破損時・初期化**: 破損したファイルは読み込みエラーになります。初期状態に戻すにはアプリ終了後に `settings.ini` を削除してください。

---

## 6. DSP アーキテクチャとアルゴリズム仕様

### 設計原則

- **コールバック内ゼロアロケーション・ゼロ I/O**: すべての FFT テーブル・窓関数・遅延線・スクラッチバッファはストリーム開始前に確保します。最大コールバックブロック長は `MAX_DSP_FRAMES = 8192` です。
- **DSP 内部の `f64` 演算と中立バイパスのビット保存**: `DspChain` 内はモノラル `f64` で直列処理し、DSP ブロック出力時に出力サンプル型へ変換します。全フィルター無効かつ声変換中立（`stft-asym` 除く）かつ非ミュート時、DSP 内部は入力ビット保存のゼロ遅延バイパスになります（経路全体では形式変換・CPAL リサンプリング・キュー・ハードウェア I/O が別途関わります）。
- **ミュート処理**: `MuteFader` が約 5 ms の線形フェードで主出力・モニター出力を同時に無音化します。ミュート中も DSP チェーン自体は停止せず継続動作するため、解除時に位相や状態の不連続を起こしません。

### 11 段階シグナルチェーン（`FILTER_STAGES`）

声の変換以外の 10 ステージはいずれも因果的処理であり、先読みやバッファリングによる追加遅延はありません（**0 サンプル**）。

1. `InputEq`（80 Hz 2 次 Butterworth HPF + 1〜16 バンド ピーキング EQ、正ゲイン合計分の自動ヘッドルーム）
2. `Limiter`（瞬時アタック・指数リリースのサンプルピークリミッター）
3. `NoiseGate`（下方エキスパンダー、40 ms 内部ホールド、自動ノイズフロア追従対応）
4. `Dereverb`（短・長包絡比較による因果的テール減衰。直接音／残響分離ではない）
5. `Deesser`（1 次相補スプリットバンド、4:1 圧縮比、高域レベルと全帯域比による動的減衰）
6. `Compressor`（変換前ハードニー・ピークコンプレッサー、メイクアップゲインなし）
7. `PreConversionEq`（1〜16 バンド ピーキング EQ）
8. `Voice`（ピッチ & フォルマント変換、下表の 8 方式）
9. `PostConversionEq`（1〜16 バンド ピーキング EQ）
10. `Level`（RMS 自動音量調整 + 6 dB ソフトニー変換後コンプレッサー + 有効時 `-1 dBFS` 内部ピークガード）
11. `Reverb`（モノラル Schroeder リバーブ: 並列コム 4 段 + オールパス 2 段。ドライ経路遅延 0）

### ピッチ変換アルゴリズム一覧（全 8 種）

`stft-asym` を除き、ピッチ・フォルマントともに `0` の初期状態は中立バイパスで DSP 遅延 0 サンプルになります（下表は変換時の値）。

| GUI 表示名 | キー名 | DSP 内部遅延（既定窓・変換時） | 48 kHz / 44.1 kHz 換算 | 仕様・制約 |
| :--- | :--- | :--- | :--- | :--- |
| **位相ロック（標準）** | `phase-locked` | 512 samples（合成窓長） | 約 10.67 ms / 約 11.61 ms | 非対称窓（既定 2048 / 512）フェーズボコーダー + ケプストラム包絡。合成窓 `256..2048` で遅延変更可。中立時 0 遅延バイパス。 |
| **スペクトル位相同期** | `pvsola-sync` | 512 samples（合成窓長） | 約 10.67 ms / 約 11.61 ms | 直接スペクトル変換による位相誤差補正。ボコーダー窓長変更可。中立時 0 遅延バイパス。 |
| **非対称 STFT** | `stft-asym` | 512 samples 固定 | 約 10.67 ms / 非対応 | **48 kHz 専用**。解析 2048・FFT 4096・合成 512・ホップ 128 固定。中立時も 512 samples 遅延（`--voice off` で 0）。Path A / B / Hybrid と True Envelope 補正強度を指定可。 |
| **AW-SB-LPPSOLA** | `aw-sb-lppsola` | 440 samples 固定 | 約 9.17 ms / 約 9.98 ms | 非対称窓サブバンド線形予測 PSOLA（47 タップ相補 FIR 分割 + 低域（入力の半分のレート: 48 kHz 時 24 kHz / 44.1 kHz 時 22.05 kHz）LPC/PSOLA + 高域残差）。窓長固定。中立時 0 遅延バイパス。 |
| **PVSOLA** | `pvsola` | 3136 samples 固定 | 約 65.33 ms / 約 71.11 ms | 位相ボコーダー時間伸縮 + Kraft §3.1 準拠のスペクトル相互相関位相リセット（式 14–18: K(m)・非対称探索・ドリフト正弦窓）+ 帯域制限リサンプリング + ケプストラム包絡。窓長固定。遅延は ratio=0.5 でも Tl=-2Rs を正しく探索できる深さ。 |
| **TD-PSOLA＋フェーズボコーダー** | `td-psola` | 5376 samples（既定 PSOLA 窓） | 112.00 ms / 約 121.90 ms | 時間領域ピッチ同期重ね合わせ。`--formant preserve` 必須。PSOLA 窓長で変動（例: 解析・合成とも 1024 なら追加ボコーダーなしで 4352 samples／48 kHz 約 90.67 ms）。フォルマント移動が非ゼロ時は後段ボコーダー合成窓長（既定 512 samples）を加算。 |
| **TD-PSOLA＋リサンプリング** | `td-psola-resampled` | 5376 samples（既定 PSOLA 窓） | 112.00 ms / 約 121.90 ms | TD-PSOLA 時間伸縮 + 帯域制限リサンプリングによる独立フォルマント処理。`--formant preserve` 必須。PSOLA 窓長で変動（例: 解析・合成とも 1024 で 4352 samples／48 kHz 約 90.67 ms）。 |
| **FD-PSOLA** | `fd-psola` | 5376 samples（既定 PSOLA 窓） | 112.00 ms / 約 121.90 ms | ピッチ同期短時間フレームの周波数領域重ね合わせ。PSOLA 窓長で変動。フォルマント移動が非ゼロ時は後段ボコーダー合成窓長（既定 512 samples）を加算。 |

### ボコーダーの計算精度（`--math-precision`）

- `standard`（既定）: 高速近似を使用。
- `accurate`（精度優先）: 位相ロック・スペクトル位相同期・PVSOLA の位相計算およびボコーダーのフォルマント補正における対数・指数計算に標準の倍精度関数を使用します。FFT の最適化（AVX2 / NEON 等）は維持され、窓長や DSP 遅延は変わりません。PSOLA のピッチ推定・補間、リサンプリングのフィルター長、および `stft-asym` は対象外です。
