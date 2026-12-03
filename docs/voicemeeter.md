# Voicemeeter 連携ガイド（Windows）

[README に戻る](../README.md) / [ガイド一覧](README.md) / [配信・通話ソフト連携](streaming-setup.md)

Windows 環境で Voicemeeter **Banana** または **Potato** の **Insert Virtual ASIO** を使い、マイク入力にもふボイスを差し込んで OBS Studio や Discord へ送る手順を説明します。

> [!IMPORTANT]
> 無印の **Voicemeeter（Standard）** には Insert Virtual ASIO ドライバがありません。この構成には **Voicemeeter Banana** または **Voicemeeter Potato** が必要です。

---

## 信号の流れ

```text
マイク
  ↓
Voicemeeter ハードウェア入力（ストリップ 1: Left / Right）
  ↓  PATCH INSERT（左右両方 In#1 Left & Right を有効化）
もふボイス（ASIO 入力 1ch → DSP 処理 → 出力 1ch・2ch）
  ↓  PATCH INSERT（返送: 1ch & 2ch）
パッチした両チャンネルの音が「変換後の声」に置き換わる
  ├── A1 → ヘッドホン（自分の声をモニター）
  └── B1 / B2（Potato は B3 も可）→ OBS Studio・Discord などの仮想マイク入力
```

> [!IMPORTANT]
> **PATCH INSERT はチャンネル単位（Left / Right 個別）** です。`In#1 Left` だけオンにしても `In#1 Right` にマイク信号があれば生声が残り、ストリップの `MONO` で混ざります。基本は **左右両方（`In#1 Left` / `In#1 Right`）をパッチし、もふボイスを「入力 `1ch`・出力 `1ch` と `2ch`」** にします（片側のみ使う場合は右側に信号がないことを確認してください）。

---

## 事前準備

1. **[Voicemeeter Banana](https://vb-audio.com/Voicemeeter/banana.htm)** または **[Voicemeeter Potato](https://vb-audio.com/Voicemeeter/potato.htm)** をインストールし、PC を再起動します。
2. 先に Voicemeeter 右上の **HARDWARE OUT → A1** でメイン出力（ヘッドホンや ASIO オーディオインターフェース）を選びます（USB マイク構成でも先に A1 を設定します）。
3. マイクを **Hardware Input 1（ストリップ 1）** に入れます。
   - **USB マイク等**: ストリップ 1 の入力選択から Windows のマイクを選択。
   - **ASIO インターフェース**: **Menu → System settings / Options…** の **PATCH ASIO Inputs to strips** で物理入力番号をストリップ 1 に割り当て。
4. もふボイス（`MofuVoice.exe`）を用意します（[導入・セットアップガイド](setup.md#アプリの入手方法)）。

---

## ステップ 1: Voicemeeter の稼働レート・バッファ確認とストリップ設定

Insert Virtual ASIO は **Voicemeeter の実稼働設定**（A1 のクロック、A1 未指定時は内部クロック）で動きます。先に稼働値を読み取ってください。

1. **Menu → System settings / Options…** で現在のサンプルレートとバッファサイズを確認します（初期例: **48000 Hz / 512 samples**）。A1 が 96000 Hz 等で動いている場合は A1 側を `44100` または `48000 Hz` へ変更します。
2. メイン画面の **Hardware Input 1** でモニター用の **A1** をオンにします（配信用 **B1** は調整完了までオフのままにしてください）。左右両方をパッチして `1ch`・`2ch` に返す基本構成では **MONO** は不要です。

### Insert の送信位置（`PRE-FX` / `POST-FX`）

**System settings** で切り替えられます（**どちらもフェーダーより前** です）。

| 設定 | 意味 | 目安 |
| :--- | :--- | :--- |
| **PRE-FX**（既定） | ストリップ FX（Gate / Comp / EQ）・フェーダーより前 | 処理をもふボイス側へ任せたい場合（推奨） |
| **POST-FX** | ストリップ FX 後・フェーダーより前 | Voicemeeter 側で前処理をかけて渡したい場合 |

---

## ステップ 2: PATCH INSERT を有効化する

1. **Menu → System settings / Options…** 最下部の **PATCH INSERT** で、ストリップ 1 の **左右両方（`In#1 Left` と `In#1 Right`）** をオンにします（`In#1 Left` のみにするのは右側に信号がないと確認できる場合のみ）。

> [!NOTE]
> ストリップ左上の **「i」** 表示は、次のステップでもふボイス（ASIO クライアント）が接続・開始した後に点灯します。

---

## ステップ 3: もふボイスを設定する

Voicemeeter を **起動した状態** でもふボイスを起動します。

1. 設定 → **「音声デバイス」** → **「詳細設定」** で **「音声バックエンド」** を **「自動」** または **「ASIO」** にします。
2. **「入出力デバイス」** で対応する Insert ドライバを選びます（Potato で Banana 用を選ばないよう注意）。

| エディション | 入出力デバイス名 |
| :--- | :--- |
| **Voicemeeter Banana** | `Voicemeeter Insert Virtual ASIO` |
| **Voicemeeter Potato** | `Voicemeeter Potato Insert Virtual ASIO` |

3. **「サンプルレート」** をステップ 1 で確認した稼働レート（`44100` または `48000` Hz）、**「詳細設定」** の **「バッファサイズ（サンプル）」** を Insert ドライバが許可する値（初期例: `512`）に合わせます。
4. **チャンネル割り当て** を PATCH INSERT に合わせます。
   - **基本（左右パッチ）**: 入力 **`1ch`**、出力 **`1ch` と `2ch`**（マイクが右なら入力 `2ch`）。
   - **片側のみ（右に信号なし）**: 入力 **`1ch`**、出力 **`1ch`** のみ。
5. **「設定を保存」** → **「音声を開始」** を押します（レートやバッファが合わず開けない場合は **「デバイス診断」** → **「ログ」** で稼働レート・対応バッファを確認）。接続されるとストリップ 1 に **「i」** が点灯します。
6. ピッチ `0`・フォルマント `0` の原音で導通確認後、**B1 がオフ（または配信・通話側のマイクがミュート）のまま** **停止 → 声の調整 → 保存 → 開始** で仕上げます。

> [!WARNING]
> **PATCH INSERT はもふボイスの接続・動作中だけ適用されます。** もふボイスを停止・切断すると Insert が外れ、生声がそのままストリップを通過します。運用中に設定変更で停止する場合は、先に配信・通話側のマイクをミュートするか **B1** を切り、再開後に **「i」** の点灯と変換音を確認してから戻してください。

---

## ステップ 4: OBS Studio / Discord への接続と配信前確認

| 用途 | Voicemeeter 側 | OBS / Discord 側 |
| :--- | :--- | :--- |
| **モニター** | ストリップ 1 の **A1** をオン | 事前準備で A1 にヘッドホンを指定 |
| **配信・通話（基本）** | 調整・**「i」** 点灯・変換音の確認後にストリップ 1 の **B1** をオン | マイク入力に **`Voicemeeter Out B1 (VB-Audio Voicemeeter VAIO)`**（旧ドライバでは `VoiceMeeter Output (VB-Audio Voicemeeter VAIO)`）を指定 |

※ Banana で **B2**、Potato で **B2 / B3** を使う場合は、配信・通話側でも同じ番号の録音デバイス（`Voicemeeter Out B2` / `B3`）を選んでください。

### 本番前のチェック

1. OBS 録音テストや Discord マイクテストで **変換後の声だけが届くこと** を確認します。
2. **処理中のミュート確認**: もふボイスを **ミュート**（`Ctrl+Shift+M` またはボタン）にして話し、配信・通話先に **生声が届かないこと** を確認します（ミュートが効くのはもふボイス通過経路のみ。漏れる場合は未パッチチャンネルや OBS / Discord の物理マイク設定を確認）。
3. **停止中の安全確認**: もふボイスを **停止** した状態でも、配信側のマイクミュート（または B1 オフ）で生声が届かないことを確認します。

---

## よくある問題

| 症状 | 確認ポイント |
| :--- | :--- |
| **Insert ドライバが出ない** | Banana / Potato を起動し、設定画面の **「デバイス一覧を更新」** を押す（無印には非対応）。 |
| **レート / バッファエラーになる** | **「デバイス診断」** → **「ログ」** で稼働レート（44100 / 48000 Hz）と許可バッファを確認して合わせる（A1 が 96 kHz 等なら A1 側を 44.1 / 48 kHz へ変更）。 |
| **動作中なのに無音** | PATCH INSERT（基本は `In#1 Left` / `Right`）、開始後の **「i」** 点灯、入出力チャンネル番号の一致を確認。 |
| **生声が混ざる / ミュートで漏れる** | 左右両方パッチ＋出力 `1ch`・`2ch` になっているか、機器のダイレクトモニターや OBS / Discord の物理マイクがオフか確認。 |
| **DAW と同時使用できない** | Insert Virtual ASIO は単一クライアント前提のため同時接続不可。 |

---

## 参考リンク（VB-Audio 公式）

- [Voicemeeter Banana 製品ページ](https://vb-audio.com/Voicemeeter/banana.htm)
- [Voicemeeter Potato 製品ページ](https://vb-audio.com/Voicemeeter/potato.htm)
- [Virtual Inputs and Outputs Names (Windows 10 and up)](https://voicemeeter.com/quick-tips-voicemeeter-virtual-inputs-and-outputs-windows-10-and-up/)
- [Connect audio apps to the VoiceMeeter Insert Driver](https://voicemeeter.com/user-guide-connect-audio-apps-to-the-voicemeeter-insert-driver/)
- [Setup a Mic with your ASIO audio interface](https://voicemeeter.com/setup-a-mic-with-your-asio-audio-interface/)
- [VoiceMeeter Banana User Manual — PATCH INSERT (PDF p.81)](https://vb-audio.com/Voicemeeter/VoicemeeterBanana_UserManual.pdf#page=81)
- [VoiceMeeter Potato User Manual — A1 設定 (PDF p.90)](https://vb-audio.com/Voicemeeter/VoicemeeterPotato_UserManual.pdf#page=90)
