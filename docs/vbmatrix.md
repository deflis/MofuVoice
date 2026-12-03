# VB-Audio Matrix 連携ガイド（Windows）

[README に戻る](../README.md) / [ガイド一覧](README.md) / [配信・通話ソフト連携](streaming-setup.md)

Windows 環境で **VB-Audio Matrix**（以下 Matrix）の **Virtual ASIO（VASIO）** スロットを使い、マイク入力をもふボイス経由でヘッドホン・仮想出力（VAIO）・別デバイスへルーティングする手順を説明します。

---

## 信号の流れ

Matrix では、ルーティンググリッド上で「マイク → VASIO → もふボイス → VASIO → 出力先」という処理ループを作ります。

```text
音源（物理 ASIO マイク入力 / WIN.IN / VAIO 等）
  ↓  Routing Grid で接続
VASIO128 の出力側（例: ch1 ＝ もふボイスの ASIO 入力 1ch）
  ↓  ASIO 接続
もふボイス（入力 1ch → DSP 処理 → 出力 1ch）
  ↓  ASIO 接続
VASIO128 の入力側（例: ch1 ＝ もふボイスの ASIO 出力 1ch）
  ↓  Routing Grid で接続
ヘッドホン出力（ASIO / WIN.OUT）や VAIO1 の出力側（Windows 録音デバイス `VBMatrix Out 1`）へ
```

---

## 事前準備

1. [VB-Audio Matrix](https://vb-audio.com/Matrix/) をインストールし、PC を再起動します。
2. マイクやヘッドホン（オーディオインターフェースまたは Windows サウンドデバイス）を Matrix の **ASIO** または **WINDOWS** スロットへ割り当てておきます。
3. もふボイス（`MofuVoice.exe`）を用意します（入手方法は [導入・セットアップガイド](setup.md#アプリの入手方法) を参照）。

---

## ステップ 1: Matrix のマスタークロックと実稼働設定を確認する

VASIO は **マスタークロック（Master スロット）** に同期して動作します。先に Matrix のマスタースロットと **Menu → System settings**（`Ctrl + ,`）で実稼働レート・バッファを読み取ってください。

1. 遅延を抑える場合は **マスタークロック** にメインの **物理 ASIO デバイス** を指定します（初期例: **48000 Hz / 512 samples**。マスターが 96000 Hz 等なら `44100` または `48000 Hz` へ変更）。
2. ソフト同期スロット（Windows / VAIO 等）まで同一設定に揃える必要はありません。もふボイスと一致が必要なのは **VASIO の稼働レート（`44100` / `48000 Hz`）と許可されるバッファ値** です。

---

## ステップ 2: Virtual ASIO（VASIO）スロットを有効化する

Matrix には複数の VASIO スロットがあります。

| スロット例 | デバイス名（例） | 同時クライアント数 | 用途の目安 |
| :--- | :--- | :--- | :--- |
| **VASIO128** | `VB-Matrix VASIO-128` | 1 | **推奨**（もふボイス専用として独占しやすい） |
| **VASIO8** | `VB-Matrix VASIO-8` | 最大 4 | 他の ASIO アプリとスロットを共有したい場合 |
| **VASIO64A / 64B** | `VB-Matrix VASIO-64A` など | 2 | 複数の ASIO アプリを併用する場合 |

手順:
1. Matrix 上部の **VASIO** スロットで、使用するスロット（初回は **VASIO128** 推奨）の **Online** を **Ctrl + クリック** して有効化します。OBS / Discord へ送る場合は **VAIO1** の **Online** も同様に有効化します。
2. **Routing Grid** の入力側（ソース）および出力側（ターゲット）に有効化したスロットが表示されることを確認します。

---

## ステップ 3: ルーティンググリッドで接続する

以下は Matrix 側の視点での「物理 ASIO のマイク入力 → もふボイス → 同じ物理 ASIO のヘッドホン出力／VAIO1」の接続例です。USB マイクなど Windows デバイスを使う場合はソースを **WIN.IN**、出力先を **WIN.OUT** や **VAIO** に読み替えてください。

1. **Menu → Routing Grid** を開きます。
2. **マイク → VASIO128**: ソース（入力側）に物理マイク入力（例: 物理 ASIO の入力 1）、ターゲット（出力側）に **`VASIO128` の出力側 ch1（もふボイスの ASIO 入力 1ch）** を選び、交差セルを **Ctrl + クリック** で接続します。
3. **VASIO128 → ヘッドホン**: ソース（入力側）に **`VASIO128` の入力側 ch1（もふボイスの ASIO 出力 1ch）**、ターゲット（出力側）にヘッドホン出力（ステレオなら L/R の 2 チャンネル）を選び、同様に **Ctrl + クリック** で接続します。
4. **VASIO128 → OBS / Discord（`VAIO1` 接続例）**: **VAIO1** が **Online** であることを確認し、Routing Grid でソース **`VASIO128` の入力側 ch1（もふボイスの ASIO 出力 1ch）** をターゲット **`VAIO1` の出力側 ch1（ステレオ時は ch1・ch2）** へ接続します。OBS / Discord のマイク入力で Windows 録音デバイス **`VBMatrix Out 1`** を選び、Matrix 側の入出力レベルと配信・通話側の入力メーターの両方が動くことを確認してください。

> [!CAUTION]
> **`VASIO128` の入力側 ch1（もふボイスの ASIO 出力 1ch）を `VASIO128` の出力側 ch1（もふボイスの ASIO 入力 1ch）へ戻す自己ループは絶対に作らないでください。** ハウリングや無音の原因になります。

---

## ステップ 4: もふボイスを設定する

1. 設定 → **「音声デバイス」** → **「詳細設定」** で **「音声バックエンド」** を **「自動」** または **「ASIO」** にします。
2. **「入出力デバイス」** で有効化した VASIO（例: **`VB-Matrix VASIO-128`**）を選びます。
3. **「サンプルレート」** をステップ 1 で確認した稼働レート（`44100` / `48000` Hz）、**「詳細設定」** の **「バッファサイズ（サンプル）」** を VASIO が許可する値（初期例: `512`）に合わせます。
4. **チャンネル割り当て** をグリッドに合わせます（上記 1ch ループ例: 入力 **`1ch`**、出力 **`1ch`** のみ）。
5. **「設定を保存」** → **「音声を開始」** を押します（開けない場合は **「デバイス診断」** → **「ログ」** で稼働レート・対応バッファ範囲を確認）。
6. 原音確認後、**停止 → 声の調整 → 保存 → 開始** で仕上げ、配信前に OBS / Discord へ **変換音だけが届き、もふボイスミュート中に生声が届かないこと** を確認します。

---

## Voicemeeter と Matrix を併用する場合のポイント

1. **ボイスチェンジを挟む場所を 1 か所に絞る**: Voicemeeter Insert か Matrix VASIO ループのどちらか一方だけを使い、二重に通さない。
2. **VASIO の稼働設定にもふボイスを合わせる**: 接続先 VASIO の稼働レート（`44100` / `48000 Hz`）と許可バッファに合わせる（Matrix のソフト同期スロットまで同一設定に固定する必要はありません）。
3. **まずは Matrix 単体の VASIO128 ループで動作確認してから拡張する**。

---

## よくある問題

| 症状 | 確認ポイント |
| :--- | :--- |
| **一覧に VASIO が出ない** | Matrix が起動しており対象 VASIO が **Online** か確認し、設定画面の **「デバイス一覧を更新」** を押す。 |
| **VASIO を開けない / レート・バッファエラー** | `VASIO128` は 1 クライアント専用のため他アプリと競合していないか確認。**「デバイス診断」** → **「ログ」** で VASIO の稼働レート（44100 / 48000 Hz）と許可バッファを確認して合わせる。 |
| **動作中なのに無音** | Routing Grid の向き（マイク入力→`VASIO128` 出力側、`VASIO128` 入力側→ヘッドホン／`VAIO1` 出力側）、もふボイスのチャンネル番号、Matrix の入出力レベルを確認。 |
| **OBS / Discord に音が届かない** | **VAIO1** が **Online** か、Routing Grid で `VASIO128` 入力側→`VAIO1` 出力側へ接続しているか、配信・通話側で録音デバイス **`VBMatrix Out 1`** を選びレベルが動くか確認。 |
| **ハウリング・二重音** | `VASIO128` 入力側→出力側の自己ループや、OBS / Discord での物理マイク同時取り込みがないか確認。 |
| **VAIO 経由の遅延が大きい** | Matrix 側の該当 VAIO スロットのレイテンシ設定を確認。 |

---

## 参考リンク（VB-Audio 公式）

- [VB-Audio Matrix 製品ページ](https://vb-audio.com/Matrix/)
- [VBMatrix User Manual — VAIO スロット仕様 (PDF p.22)](https://vb-audio.com/Matrix/VBMatrix_UserManual.pdf#page=22)
- [VBMatrix User Manual — マスタークロック設定 (PDF p.29)](https://vb-audio.com/Matrix/VBMatrix_UserManual.pdf#page=29)
- Voicemeeter を使う場合: [Voicemeeter 連携ガイド](voicemeeter.md)
