# azooKey for Windows

[AzooKeyKanaKanjiConverter](https://github.com/azooKey/AzooKeyKanaKanjiConverter)を利用した、Windows向けの日本語入力システム（IME）です。

> [!WARNING]
> 現在開発中のため、安定性や機能は保証できません。自己責任でお使いください。

## インストール

[Release](https://github.com/fkunn1326/azooKey-Windows/releases)から`azookey-setup.exe`をダウンロードして実行してください。開発中の最新版は、GitHub Actionsの各実行の成果物`azookey-setup`からも入手できます（GitHubへのログインが必要です）。

- 64ビット版のWindowsが必要です。入力するアプリは64ビット版・32ビット版のどちらでも使えます。
- インストールには管理者権限が必要です。インストール先は`C:\Program Files\Azookey`に固定されており、`/DIR=`などで変えることはできません。
- 必要に応じて、Visual C++ ランタイム（x64・x86）とWebView2ランタイムも一緒にインストールされます。設定アプリもここで入ります。
- 変換エンジンと候補ウィンドウは、タスク「Azookey Startup」によって、PCのすべてのユーザーのログオン時に起動します。

### 更新

- 動いているazooKeyを止めてからファイルを入れ替え、止めたすべてのセッションで起動し直します。
- IMEを読み込んでいるアプリが使っているファイルは、PCの再起動時に置き換わります。セットアップが再起動を求めたら、再起動してください。
- 以前の版が別のフォルダーにある場合は、新しい版を入れ終えてから削除します。途中で取り消した場合、以前の版はそのまま残ります。

### アンインストール

Windowsの「設定」→「アプリ」から削除できます。設定・ユーザー辞書・学習データ（`%APPDATA%\Azookey`）は残るため、不要なら手動で削除してください。

## 使い方

### 入力モードの切り替え

| キー | 動作 |
|---|---|
| `Ctrl + Space` | 英数とかなを切り替え |
| `` Alt + ` `` | 英数とかなを切り替え |
| 半角/全角 | 英数とかなを切り替え |
| `VK_IME_ON` (`0x16`) | かなへ切り替え |
| `VK_IME_OFF` (`0x1A`) | 英数へ切り替え |

入力中に切り替えると、表示中の文字を確定してから切り替わります。アプリがIMEのオン・オフを切り替えた場合も、それに従います。

`Ctrl + Space`と`` Alt + ` ``は、設定アプリで個別に無効にできます。`Shift + Space`は、アプリの操作とぶつかりやすいため割り当てていません。

### 入力中のキー

「入力中」はひらがなを打っている状態です。ライブ変換が有効なら、変換結果と候補の一覧も表示されます。「変換中」は、Spaceなどで変換して候補を選んでいる状態です。

| キー | 入力中 | 変換中 |
|---|---|---|
| Space / Tab | 変換する | 次の候補へ |
| ↓ | 候補の一覧が出ていれば次の候補へ。出ていなければ変換する | 次の候補へ |
| ↑ | 前の候補へ | 前の候補へ |
| Enter | 表示どおりに確定する | 選んだ候補を確定する |
| Backspace | 1文字消す | 1文字消して入力中に戻る |
| Esc | 入力を取り消す | 入力を取り消す |
| 文字キー | 入力を続ける | 選んだ候補を確定し、続けて入力する |
| F5 | いい感じ変換（有効時） | いい感じ変換（有効時） |
| F6〜F10 | ひらがな・全角カタカナ・半角カタカナ・全角英数・半角英数に変える | 同左 |
| ← / → | 何もしない（文字の末尾から動かない） | 同左 |

- 候補が入力の一部だけに当たるときは、Enterでその部分を確定し、残りの入力を続けます。
- かなモードでは、数字キーも入力として扱います。
- 入力中に`Ctrl`を使うショートカットを押すと、入力中の文字を取り消してから、ショートカットをアプリに渡します。

### 予測候補の選択中

予測変換が有効なとき、確定後に出る予測候補では次のキーを使います。

| キー | 動作 |
|---|---|
| Enter | 候補を確定し、続く予測候補を表示する |
| Space / Tab / ↓ | 次の候補へ |
| ↑ | 前の候補へ |
| Esc / Backspace | 予測候補を閉じる |
| 文字キー | 予測候補を閉じ、新しく入力を始める |

## 機能

### ライブ変換

既定で有効です。入力中に、変換結果と候補の一覧を更新し続けます。無効にすると入力中は変換せず、SpaceまたはTabで変換します。

### 学習

確定した候補を、次からの候補の順位に反映します。設定アプリで次のどれかを選べます。

- 学習する（既定）
- 新たな学習を停止：これまでの学習は使い、新しくは学習しません。
- これまでの学習を反映しない

学習履歴は設定アプリからリセットできます。学習データは`%APPDATA%\Azookey\LearningMemory`に保存し、同じユーザーのすべてのセッションで共有します。保存はアプリを閉じたときやIMEを切り替えたときに裏で行い、新しく学習したことがなければ書き直しません。ほかのセッションが保存した内容は、次に入力を始めたときに読み込みます。

### 予測変換

既定で無効です。有効にすると、変換を確定した直後に、続きそうな語の候補を表示します。予測候補を確定すると、さらに続く予測候補を表示します。

### ユーザー辞書

「読み → 単語」を登録できます。登録した単語は、変換エンジンにすぐ反映されます。読みと単語には、タブや改行などの制御文字は使えません。

| | 対応する形式 |
|---|---|
| インポート | JSON、TSV、Microsoft IME形式のテキスト辞書 |
| エクスポート | JSON、TSV、Microsoft IME向けUTF-16LEテキスト |

### 外観

候補ウィンドウの次の項目を設定できます。

- 配色（ライト・ダーク・システム）
- 背景色・文字色・アクセント色
- 選んだ候補の背景色と枠の色
- 背景画像（4 MiBを超える画像は表示されません）
- カスタムCSS

### Zenzai

ニューラルネットワークによるかな漢字変換です。設定アプリの「Zenzai」で有効にします（既定は無効）。「変換モデル」で次の4種類から選べます。変更は再起動せずに次の変換から反映されます。旧モデルのzenz-v3-smallを選んでいた場合は、zenz-v3.5-xsmallに移行します。

- [zenz-v3.5-xsmall](https://huggingface.co/Miwa-Keita/zenz-v3.5-xsmall-gguf)（既定）：HC4方式の軽量モデルです。GPUを選んだ場合も、一部の演算にはCPUを使用します。
- [zenz-v3.2-small](https://huggingface.co/Miwa-Keita/zenz-v3.2-small-gguf)：v3.2の標準サイズのモデルです。
- [zenz-v3.2-xsmall](https://huggingface.co/Miwa-Keita/zenz-v3.2-xsmall-gguf)（軽量）：CPU負荷やメモリ使用量を抑えたい場合に適しています。
- [Nagamochi v1 Stage 2](https://huggingface.co/Miwa-Keita/nagamochi-v1-stage2-gguf)：長い文脈と訂正履歴を利用するRWKV-7モデルです。

Nagamochiは入力位置の直前から最大256 UTF-16コード単位を参照します。学習が有効な場合、第1候補以外を選んで確定した読みと表記を最大256件まで端末内に保存し、読みが一致する訂正を再利用します。読み取り専用の設定では保存済みの履歴だけを利用し、学習を無効にすると履歴を参照しません。学習データのリセットで訂正履歴も削除されます。

4種類ともMiwa-Keitaが公開したGGUFを変更せずに同梱しています。zenz-v3.5-xsmallはQ8_0版、ほかはQ5_K_M版です。Zenz各モデルとNagamochiのトークナイザーは[CC BY-SA 4.0](https://creativecommons.org/licenses/by-sa/4.0/)、Nagamochiの重みは[Apache License 2.0](https://huggingface.co/Miwa-Keita/nagamochi-v1-stage2-gguf/blob/main/LICENSE)です。

- **変換プロファイル**：設定すると、プロファイルに合わせた候補を出します。
- **個人最適化**：[Tuner](https://github.com/azooKey/Tuner)で作った`p13n_v1`ディレクトリを指定します。必要なファイル（`original_*.marisa`と`lm_*.marisa`）がそろっているかを確かめてから読み込みます。反映の強さは0〜1で設定でき、既定は0.5です。
- **バックエンド**：全4モデルでVulkanとCPUを選べます。以前の設定でCUDAを選んでいた場合はVulkanに移行します。Vulkanが使えない場合はCPUで動きます。変更はPCの再起動後に反映されます。
  - **自動**：「自動」を選ぶたびに、現在のモデルでCPUとVulkanの推論時間を計測し、速い方を使います。同じ速度の場合やVulkanを計測できない場合はCPUを使います。モデルを変更したときも計測します。起動時は、CPU・GPU・グラフィックスドライバー・Vulkanの利用可否に変更がある場合や、有効な計測結果がない場合に限り計測します。
  - **Vulkan**（既定）：GPUのドライバーに含まれているため、追加のインストールは不要です。
  - **CPU**：zenz-v3.2の2モデルでは、AVX2・FMA・F16Cに対応するCPUでAVX2版を使います。それ以外はAVX版を使います。

### いい感じ変換

OpenAI互換のChat Completions APIを使って、入力中の文字を言い換えた候補を作ります（既定は無効）。

- 設定アプリで、エンドポイント・モデル・APIキー・変換の指示・タイムアウト（1〜60秒、既定は10秒）を設定します。
- APIと通信するのは、入力中にF5を押したときだけです。候補は最大5件表示します。
- 結果を待っている間も入力を続けられます。待っている間に入力が変わったり別のアプリに移ったりすると、その結果は表示しません。F5を続けて押すと、新しい要求が前の要求に置き換わります。
- エンドポイントにはHTTPSが必要です。HTTPは、ループバックアドレス（`localhost`、`127.0.0.1`、`[::1]`など）だけで使えます。
- APIキーは設定ファイルにそのまま保存されます。設定ファイルを人に渡さないでください。

## 設定

設定アプリには「全般」「外観」「ユーザー辞書」「Zenzai」のページがあります。設定は`%APPDATA%\Azookey\settings.json`に保存されます。

- 不正な値の項目だけを既定値として読み込み、ほかの項目はそのまま使います。
- ファイル自体を読み込めない場合、設定アプリはエラーを表示し、ファイルを上書きしません。変換エンジンとIMEは、読み込みに失敗しても既定値を覚えておかず、次に読み直します。
- 保存した設定は、そのセッションの変換エンジンにすぐ伝わります。ほかのセッションでは、次に入力を始めたときに反映されます。Zenzaiのバックエンドの変更だけは、PCの再起動が必要です。

## 仕組み

| 部品 | ソース | 役割 |
|---|---|---|
| `azookey_windows.dll` | `crates/client` | TSFのテキストサービスです。入力するアプリに読み込まれます（64ビット版と32ビット版）。 |
| `azookey-server.exe` | `crates/server`、`server-swift` | 変換エンジンです。AzooKeyKanaKanjiConverterをSwiftから呼び出します。 |
| `ui.exe` | `crates/ui` | 候補ウィンドウと入力モードの表示です（WebView2）。 |
| `launcher.exe` | `crates/launcher` | 変換エンジンと候補ウィンドウを起動し、終了したら起動し直します。Zenzaiのバックエンドもここで選びます。 |
| 設定アプリ | `frontend` | Tauriで作った設定画面です。 |
| — | `crates/shared` | 設定の読み書きと、プロセス間通信の定義です。 |

IMEは、変換エンジンや候補ウィンドウと、名前付きパイプ上のgRPCで通信します。パイプはログオンセッションごとに分かれており、セッションごとに変換エンジンと候補ウィンドウが1つずつ動きます。

| 場所 | 内容 |
|---|---|
| `%APPDATA%\Azookey\settings.json` | 設定とユーザー辞書 |
| `%APPDATA%\Azookey\LearningMemory` | 学習データ |
| `%LOCALAPPDATA%\Azookey\WebView2\Session<番号>` | 候補ウィンドウのWebView2のデータ（セッションごと） |
| `%LOCALAPPDATA%\Azookey\logs` | デバッグビルドのIMEのトレースログ |

## コミュニティ

### 開発を支援する

- [GitHub Sponsors (Miwa)](https://github.com/sponsors/ensan-hcl)：変換エンジンの開発者
- [Patreon (fkunn1326)](https://www.patreon.com/c/fkunn1326)：Windowsに移植した人

## 開発に参加する

### 必要なもの

- [Rust](https://www.rust-lang.org/tools/install)（1.89以上）と、32ビット版のDLL用のターゲット（`rustup target add i686-pc-windows-msvc`）
- [Swift for Windows](https://www.swift.org/install/windows/) 6.3.3（CIと同じバージョンです）
  - Swift 6.0系では、C++相互運用を含むビルドが今のMSVCの標準ライブラリに対応していません。
  - Swift 6.3.3のClang 21は、Visual Studio 2026（MSVC 14.52）の標準ライブラリを使えません。Visual Studio 2022（MSVC 14.44）を使ってください。
- [CMake](https://cmake.org/download/) 3.20以上とVisual Studio 2022の「C++によるデスクトップ開発」
- [Vulkan SDK](https://vulkan.lunarg.com/sdk/home) 1.4.328.1
- [protoc](https://protobuf.dev/installation/)
- [Node.js](https://nodejs.org/en/download/)
- [Inno Setup](https://jrsoftware.org/isinfo.php)（6.4以上）
- [cargo-make](https://github.com/sagiegurari/cargo-make)（`cargo install --force cargo-make`）

### ソースと素材の取得

サブモジュールも必要なため、`--recursive`を付けてクローンします。

```
git clone https://github.com/fkunn1326/azooKey-Windows --recursive
```

ビルドの前に、設定アプリの依存パッケージと、llama.cppのビルド済みバイナリ・Zenzaiのモデルを用意します。CIと同じものを、リポジトリの直下で次のように取得できます（PowerShell）。

```powershell
cd frontend; npm ci; cd ..

$base = "https://github.com/fkunn1326/llama.cpp/releases/download/b4846"
$zips = @{
  "llama_cpu"      = "llama-b4846-bin-win-avx-x64.zip"
  "llama_cpu_avx2" = "llama-b4846-bin-win-avx2-x64.zip"
  "llama_vulkan"   = "llama-b4846-bin-win-vulkan-x64.zip"
}
foreach ($dir in $zips.Keys) {
  Invoke-WebRequest "$base/$($zips[$dir])" -OutFile "$env:TEMP\llama.zip"
  Expand-Archive "$env:TEMP\llama.zip" -DestinationPath $dir -Force
}
Copy-Item llama_cpu\llama.lib server-swift\

.\download-models.ps1
.\server-swift\native\build.ps1
```

`build.ps1`はzenz-v3.2、zenz-v3.5、RWKV-7用の推論ライブラリをビルドします。Swiftのテストを動かすときは、`llama_cpu`と`server-swift`をPATHに加えてください。

### ビルド

```
cargo make build --release
cargo make build --debug
```

`--release`か`--debug`のどちらかを必ず付けてください。次の順に実行します。

1. `cargo fmt`
2. 変換エンジン（Swift）のビルド
3. Rustのビルド（x64のworkspaceと、x86のIME）
4. 設定アプリのビルド
5. `build`フォルダーへのコピー
6. インストーラーの作成

できあがったファイルは`build`フォルダーに入ります。インストーラーは`build\azookey-setup.exe`です。

### 手元で動かす

`launcher.exe`を管理者権限で実行すると、変換エンジンと候補ウィンドウが起動します。

- launcherは、これらが終了すると起動し直します（失敗が続くと、最大60秒まで間隔を空けます）。止めるときは、先に`launcher.exe`を終了してください。
- launcherは1つのセッションにつき1つだけ動きます。
- 管理者権限なしで実行すると、候補ウィンドウはUIAccessなしで動きます。そのため、管理者権限で動くアプリなどの上には表示されません。

IMEは`regsvr32.exe`で登録します。登録を解除するときは`/u`を付けて実行してください。

```
regsvr32.exe "path\to\build\azookey_windows.dll" /s
regsvr32.exe "path\to\build\x86\azookey_windows.dll" /s
```

#### 開発時のヒント

- 開発は、仮想マシンか専用のPCで行うことをおすすめします。IMEがクラッシュすると、Windowsが固まることがあります。
- IMEを使っているアプリ（メモ帳など）を終了しないと、登録を解除できないことがあります。
- デバッグビルドのIMEは、`%LOCALAPPDATA%\Azookey\logs`にトレースログを出力します。Chromeのトレースビューアーで開けます。

### テスト

どれもWindowsで実行します。

| テスト | コマンド |
|---|---|
| Rustの単体テスト | `cargo test --locked -p shared -p azookey-server -p azookey-windows --lib`<br>`cargo test --locked -p ui -p launcher` |
| Swiftの単体テスト | `swift test --package-path server-swift` |
| 設定アプリの型チェックとビルド | `cd frontend; npm run build` |
| スモークテスト | `target\release\azookey-smoke.exe --start <buildフォルダー>` |
| TSFテスト | 下記を参照 |

スモークテストは、`launcher.exe`を起動してから、IMEと同じ名前付きパイプで変換エンジンと候補ウィンドウを操作し、応答と遅延を確かめます。変換エンジンの状態を書き換えるため、仮想マシンなど使い捨ての環境で実行してください。

#### TSFテスト

`azookey-tsf-test`は、アプリと同じようにIMEのDLLをTSF経由で読み込み、キーを送って文書に表示される内容を確かめます。IMEがクラッシュした場合もテストは失敗します。

手元で実行するときは、DLLを登録して`launcher.exe`を起動してから、DLLと同じビット数のテストを実行してください。テスト用のウィンドウがキーボードフォーカスを取るため、実行中はPCを操作しないでください。

```
cargo build --release -p tsf-test
target\release\azookey-tsf-test.exe --expect-dll "path\to\build\azookey_windows.dll"

cargo build --release -p tsf-test --target i686-pc-windows-msvc
target\i686-pc-windows-msvc\release\azookey-tsf-test.exe --expect-dll "path\to\build\x86\azookey_windows.dll"
```

#### CI

- **validate**：単体テスト、設定アプリの型チェックとビルド、workspace全体の`cargo check`を実行します。
- **build**：
  - Swiftのテストのあと、`cargo make build --release`でインストーラーまで作ります。
  - 読み取り専用のフォルダーに置いたビルドで、スモークテストを実行します。
  - x64版とx86版のIMEで、TSFテストを実行します。
  - 最後に、単体テストとTSFテストのカバレッジを計測します。

カバレッジは、ジョブのサマリーと成果物`coverage`で確認できます。成果物には、HTML、lcov、デバッグビルドのIMEのトレースログが入っています。変換エンジン（`azookey-server`）と候補ウィンドウ（`ui.exe`）はリリースビルドのまま動かすため、これらのプロセスで実行されるコードは計測されません。

## 関連

- [azooKey/azooKey](https://github.com/azooKey/azooKey)：iOS / iPadOS向けの日本語キーボードアプリ
- [7ka-Hiira/fcitx5-hazkey](https://github.com/7ka-Hiira/fcitx5-hazkey)：fcitx5向けのLinux版azooKey
- [azooKey/AzooKeyKanaKanjiConverter](https://github.com/azooKey/AzooKeyKanaKanjiConverter)：azooKeyの変換エンジン

## 参考

本プロジェクトの開発にあたり、以下のリソースを参考にしました。ありがとうございます！

- [OMAMA-Taioan/khiin-rs](https://github.com/OMAMA-Taioan/khiin-rs/tree/master/windows)
- [google/mozc](https://github.com/google/mozc/tree/master/src/win32/tip)
- [microsoft/Windows-classic-samples](https://github.com/microsoft/Windows-classic-samples/tree/main/Samples/Win7Samples/winui/input/tsf/textservice)
- [dec32/ajemi](https://github.com/dec32/ajemi)
- https://zenn.dev/mkpoli/scraps/6dc57fcd0335cf
