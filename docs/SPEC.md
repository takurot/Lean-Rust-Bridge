# Lean-Bridge 機能仕様書 v0.2

設計レビュー反映案 ｜ 2026-12-12 ｜ 対象読者 Rust・Lean実装者、CI管理者

**Leanで証明した参照モデルを実行し、同じ入力に対するRust実装の成功・失敗と返り値を比較する。** 型とテストの接続部分を自動生成する。参照モデルの振る舞い、要求の妥当性、証明は開発者が管理する。

## 1. 設計レビューと採用判断

P0は検証結果の信頼性またはビルド成立に関する問題。P1はMVPの運用開始までに解消する問題。

| 優先度 | 原案で起きる問題 | v0.2での決定 |
|---|---|---|
| P0 | Okだけ検査すると常時Errが合格する。上限だけでは増加しないカウンタも合格する | 成功・失敗、全フィールド、エラー内容を比較。業務要件を独立の事後条件にする |
| P0 | 遷移の型と定理名だけでは証明対象が決まらない | 実行可能な参照遷移と、ツールが要求する命題を固定する |
| P0 | Decidableがあっても任意のLean式をRustへ正しく変換できるとは限らない | 常駐Lean実行ファイルを先行。変換器は後続で限定導入 |
| P0 | ビルド成功や文字列検査では未証明の間接依存、対象定理の削除を見落とす | 生成した型検査と公理依存監査を必須化 |
| P0 | 統合テストから非公開型を参照できない。外部型への外部トレイト実装にも制約がある | 公開ライブラリAPIとローカルなStrategy生成関数を使う |
| P1 | synの構文情報から名前解決、純粋性、マクロ展開結果は確定できない | 入力文法を限定し、生成コードもコンパイルする。純粋性は利用者の契約 |
| P1 | ファイル全体のハッシュは無関係な変更を拾い、ヘッダだけでは手編集を検出できない | 正規化した契約、全生成物の再生成比較、実行記録を分離 |
| P1 | 棄却過多、テスト0件、通信障害が合格や反例に紛れる | 有効件数、完了通知、障害分類、再実行用入力を必須化 |

**採用の代償**　参照遷移をLeanでも記述する工数とプロセス間通信が増える。決定的で出力が一意な小さな状態機械を初期対象とする。複数の正解がある配車最適化などには、将来、許容結果を判定する関係仕様を別モードで提供する。[関係仕様モード RFC](RELATIONAL_SPEC_RFC.md)を参照。

## 2. 保証範囲

| 検査 | 合格時に主張できること | 残る限界 |
|---|---|---|
| 構造同期 | 選択した型・関数と生成物が現在の生成規則に一致する | 関数本体の意味の一致は分からない |
| Lean証明 | 指定した前提下の全入力で参照モデルが要求命題を満たす | 前提・要求が製品要件を網羅するかはレビューが必要 |
| Rust適合テスト | 実行した入力で結果が一致し、事後条件が成立した | 未実行入力、他のビルド構成、実システム全体には一般化しない |

信頼する要素はLeanカーネル、許可公理、コンパイラ、ランタイム、生成器、通信コーデック、テストランナー、実行環境。Rust実装の正しさを証明する機能は提供しない。検証対象は利用者が管理する信頼済みプロジェクトとし、未審査のPRは秘密情報を渡さない隔離CIで実行する。

## 3. 最初に動かす例と判定規則

上限3のカウンタを使う。状態は count を持つ。初期値は0、入力は Inc と Dec。状態の有効条件は count ≤ 3。事後条件は以下の各行を必要十分条件として記述し、参照遷移を呼び出さずに判定する。

| 事前状態 | Inc | Dec |
|---|---|---|
| 0 | Ok(1) | Err(Empty) |
| 1 | Ok(2) | Ok(0) |
| 2 | Ok(3) | Ok(1) |
| 3 | Err(Full) | Ok(2) |

表の整数はStateのcountを略記したもの。成功時の増減は自然数に拡張して比較する。エラー時には返却状態がないため、外部の状態が不変であるという主張は行わない。

| 故意に入れる不具合 | 8入力中の結果不一致数 | 反例の一例 |
|---|---:|---|
| 常にErr(Full) | 7 | 0, Inc |
| 成功時だけ入力状態をそのまま返す | 6 | 1, Dec |
| EmptyをFullに置換 | 1 | 0, Dec |
| 境界でも成功し4を法として循環 | 2 | 3, Inc |

この表は判定器の受け入れ基準。件数は全入力を個別に比較する専用試験で確認する。通常のverifyは最初の反例で停止してよい。全8件は固定回帰入力として保持し、乱数の出方に依存させない。

## 4. 入力契約と抽出

### 4.1 Rust

MVPはCargoのライブラリ1個、対象ファイル1個、遷移1個。対象を構成するユーザー定義型は同じモジュールに置く。設定でソースと公開モジュールパスを対応付ける。未登録の専用属性を避け、Rustのdoc属性としても読める行を採用する。

```rust
/// @lean_bridge model
#[derive(Clone, Debug)]
pub struct State { pub count: u8 }

/// @lean_bridge model
#[derive(Clone, Debug)]
pub enum Event { Inc, Dec }

/// @lean_bridge model
#[derive(Clone, Debug)]
pub enum Error { Full, Empty }

/// @lean_bridge transition
pub fn step(s: State, e: Event) -> Result<State, Error> {
    match e {
        Event::Inc if s.count < 3 => Ok(State { count: s.count + 1 }),
        Event::Dec if s.count > 0 => Ok(State { count: s.count - 1 }),
        Event::Inc => Err(Error::Full),
        Event::Dec => Err(Error::Empty),
    }
}
```

- synでdoc値をtrimし完全一致で認識する。未知の指示、重複、対象0件、未登録の参照型はエラー。公開ドキュメントに指示が表示され得る。
- pubの自由関数、値引数2個、標準Resultを要求。公開到達性、正確な引数・戻り値は生成テストで関数ポインタ型に代入して再検査する。全型にCloneとDebugを要求する。
- 対象宣言のジェネリクス、参照、型別名、独自Result、条件付き宣言、マクロ生成宣言、async、unsafe fn、再帰型を対象外とする。静的に判別できる違反を診断する。外側のcfgやビルド時生成を完全検出できるとは保証しない。
- 関数本体は変換しない。時刻、乱数、共有状態、I/O、外部副作用への非依存と停止性は開発者が担保する。所有権を渡す前に入力を保存し、期待値・実測値の記録に使う。

### 4.2 型変換

| Rust | Lean | 制約 |
|---|---|---|
| bool | Bool | JSON真偽値 |
| u8, u16, u32, u64 | UInt8, UInt16, UInt32, UInt64 | 通信は符号なし10進文字列。範囲外は拒否 |
| i8, i16, i32, i64 | Int8, Int16, Int32, Int64 | 通信は符号付き10進文字列。範囲外、先頭ゼロ、正符号、負のゼロは拒否 |
| Option<T> | Option T | `{"tag":"None"}` または `{"tag":"Some","value":...}`。フィールド省略と null は拒否 |
| Vec<T> | List T | JSON配列。要素数の上限を設定する |
| String | String | JSON文字列。UTF-8バイト数の上限を設定する |
| 名前付きstruct | structure | 全フィールド公開、空でない |
| enum | inductive | unit、タプルペイロード、名前付きペイロード。Event も同じ形式 |
| Result<T,E> | Except E T | 最上位の返り値のみ。Okとerrorの順序に注意 |

生成型にReprとDecidableEqを導出する。識別子はASCIIに限定し、予約語・重複は診断する。usize、浮動小数点、非同期処理は対象外。

**コレクションの長さ**　`[generation.max_lengths]` の引用符付きキーに型宣言上のパスを指定する。構造体は `"State.notes"`、単項タプルバリアントは `"Event::Rename"`、名前付き・複数タプルのフィールドは `"Event::Set.name"`・`"Event::Set._0"` を使う。入れ子では Vec 要素に `.item`、Option の Some に `.some` を付ける。上限 0 は空のみを許す。設定不足、未使用キー、最大エンコード時に IPC フレーム上限を超える設定は拒否する。コレクションを含む入力にはランダム検証を使う。`auto` はランダムへ戻り、`exhaustive` は設定エラーになる。

**演算契約**　固定長型の一致だけでは計算の意味は決まらない。各対象でオーバーフローをエラー、飽和、ラップのどれとして扱うか仕様に明記する。既定例は境界を先に判定してエラーを返す。Rustでは必要に応じてchecked_*等を明示し、Leanでは符号なし型はNat、符号付き型はIntへ拡張してから範囲判定する。ゼロ除算や過大シフトも個別に規定する。panicは通常のErrに読み替えない。

## 5. Lean契約と証明の監査

以下は生成側が要求する型の表記。Spec名前空間内で開発者が実体を定義する。Stepは生成した型別名。証明用の任意のPropは補題として使用可能。実行境界には計算可能なBoolを使う。

```lean
abbrev Step := State → Event → Except Error State
-- initial : State
-- inv     : State → Bool
-- step    : Step
-- post    : State → Event → Except Error State → Bool

def validResult (r : Except Error State) : Bool :=
  match r with
  | .ok t    => inv t
  | .error _ => true

def InitGoal : Prop := inv initial = true

def StepGoal : Prop :=
  ∀ (s : State) (e : Event), inv s = true →
    validResult (step s e) = true ∧ post s e (step s e) = true
```

1. 生成器が型とStepを出力し、利用者がinitial、inv、step、postを定義する。validResultと両Goalは別の生成モジュールで定義する。イベントに事前条件を設けず、業務上の拒否も結果として扱う。
2. 利用者がinit_ok、step_okを証明する。生成Auditモジュールで `example : InitGoal := init_ok` と `example : StepGoal := step_ok` を型検査する。別の弱い命題や削除された証明は失敗する。
3. 固定版のLean環境から必須定理・実行定義の推移的な公理依存を取得する。標準許可集合はpropext、Classical.choice、Quot.sound。sorryAx、その他の公理、監査結果欠落は失敗。監査は毎回実行し、ビルドログやソース内の文字列検索に依存しない。対象外の未使用補題は保証範囲外。
4. 利用者の実行定義は全域のdefに限定する。プロジェクト側のpartial、unsafe、extern、implemented_by等の実行差し替えを禁止し、監査可能範囲を固定版で検証する。標準ライブラリとコンパイラは信頼境界に含める。
5. InitGoalは空の有効状態集合を排除する。postが恒真、stepが常時エラーといった弱い仕様は依然成立し得る。独立に作る期待値付き回帰例を必須とし、仕様変更時に証明と例の両方をレビューする。

## 6. 生成物と同期

| パス | 管理 | 内容 |
|---|---|---|
| spec/Generated/Counter.lean | sync | 型、Step、コーデック |
| spec/Models/Counter.lean | 利用者 | initial、inv、step、post |
| spec/Generated/Goals.lean | sync | Modelsをimportし、要求命題を定義 |
| spec/Proofs/Counter.lean | 利用者 | Goalsをimportし、定理を証明 |
| spec/Generated/Audit.lean | sync | Proofsをimportし、型と依存を検査 |
| spec/Generated/Oracle.lean | sync | Goalsをimportし、評価要求に応答 |
| tests/lean_bridge_generated.rs | gen-tests | 値生成、変換、比較、反例保存 |
| lean-bridge/cases.jsonl | 利用者 | 独立に記述する回帰入力と期待値 |
| target/lean-bridge/ | 一時出力 | 実行別レポート、反例、監査結果 |

- initはLake設定・固定ツールチェーン・設定例を作成。syncはModelsとProofsの雛形を初回のみ排他的に作成する。未実装箇所は明示し、雛形のままではverifyに合格しない。既存ファイルの削除・改名は提案のみに留める。
- IRはバージョン、対象ID、完全パス、型と各要素の宣言順、関数シグネチャ、変換規則を保持。位置情報は診断用に分離。UTF-8、LF、固定キー順、時刻・絶対パスなしで正規化しSHA-256を計算する。
- 同一バージョン・入力・設定で生成バイト列を固定する。変更なしなら書き込まない。変更時は一時ファイルから置換する。管理マーカーのない既存ファイルとの衝突は停止する。
- verifyは期待ファイル一覧と全内容をメモリ上で再生成比較する。欠落・余分な管理ファイル・手編集もドリフト。手書き仕様の変更は再ビルド・再監査・再テストの対象。Rust本体だけの変更でもテストは省略しない。
- 実行記録にはIR、モデル、証明、回帰例、対象ソース、生成物、設定、ロックファイルの各ハッシュとツール版・ビルド構成を含める。これらを証明結果の代用にしない。

## 7. テスト実行と通信

### 7.1 参照モデルの呼び出し

Rust製CLIはLakeで監査プログラムとオラクルを明示的にビルドする。対象実行ごとにオラクルを1回起動し、標準入出力でUTF-8 JSON Linesを逐次交換する。ログはstderr。Leanツールチェーンは別途必要。起動時にプロトコル版、対象ID、IRダイジェストを照合する。古い実行ファイルの流用を避け、現在のビルドで取得したパスをテストに渡す。

以下は起動後の1往復。実測値は期待値の算出に使用せず、postとvalidResultの検査に使う。

```json
{"v":1,"id":17,"op":"check","state":{"count":"3"},"event":{"tag":"Inc"},"actual":{"ok":{"count":"0"}}}
```

```json
{"v":1,"id":17,"valid":true,"expected":{"err":{"tag":"Full"}},"actualValid":true,"post":false}
```

- 事前にvalidate操作でinvを評価する。無効状態ならRustを呼び出さず棄却する。checkでも再確認し、不整合は実行障害。checkのexpectedは常にLeanのstepから計算する。
- 結果はokまたはerrを一つだけ持つ。enumはtagと必要時のみvalue。整数は0または先頭0のない10進表現。未知キー、重複、欠落、範囲外、応答ID不一致を拒否。比較は正規化した構造値で行い、利用者定義のPartialEqには依存しない。
- 期待結果自身がvalidResultまたはpostに違反した場合は証明と評価経路の不整合として停止する。実測値と期待値が異なる、あるいは実測値が条件に違反した場合は反例。固定例では独立の期待値にも両者を照合し、モデル側の不一致を区別する。
- 1行上限1 MiB、応答期限5秒、テスト全体の期限120秒を初期値とする。EOF、タイムアウト、異常終了時は処理を打ち切り、子プロセスを回収する。通信障害を通常の失敗値に変換して縮小しない。

### 7.2 入力生成と縮小

1. 回帰例を最初に実行する。各Eventにつき最低1件の有効な例を必須とする。無効例は設定エラー。成功と失敗の両方がある仕様は双方の例を用意する。
2. 統合テスト内に `state_strategy()` と `event_strategy()` を生成する。構造体はフィールドごとのStrategyを合成。整数は全域の一様生成と0、1、最大値直前、最大値の重点生成を混ぜる。符号付き整数では全域の一様生成と MIN、MIN+1、-1、0、1、MAX-1、MAX の重点生成を混ぜる。`[generation.ranges]` は符号なしフィールドに適用する。設定範囲は生成だけを制限し、定理の前提を変更しない。
3. 有効なランダム入力を対象ごとに1,000件実行。固定例と縮小試行は件数に含めない。棄却上限超過は検査不足。稀な有効状態には生成範囲または構成的な状態生成器を指定できる。
4. panicは捕捉できた場合に入力とともに失敗記録を残す。abortやハングで判定を完了できない場合は実行障害。縮小候補にも同じ有効条件を適用し、元の失敗分類を保てた候補を保存する。大域的な最小性は保証しない。
5. 元入力、縮小後入力、期待値、実測値、失敗分類、seed、乱数アルゴリズム、依存版、対象ID、IRダイジェストを保存。replayは保存入力を直接使用する。IR不一致時は変換を暗黙に行わず停止する。

## 8. CLIとCI

```toml
schema_version = 1

[project]
rust_manifest = "Cargo.toml"
lean_dir = "spec"
generated_tests_path = "tests/lean_bridge_generated.rs"

[target]
id = "Counter"
source = "src/counter.rs"
module = "counter"
transition = "step"
cases_file = "lean-bridge/cases.jsonl"

[generation.ranges]
"State.count" = [0, 3]

[verification]
oracle_mode = "bridge"
proptest_cases = 1000
max_rejects = 10000
seed = 42
oracle_timeout_ms = 5000
test_timeout_ms = 120000
```

パスは設定ファイル基準。未知キー、空の範囲、型外の端点、0件の試行を拒否する。指定範囲の両端を含む。Cargoのlib名はmetadataから取得する。依存追加はinitで必要なdev-dependenciesと手順を提示し、既存manifestを無断変更しない。

有効状態が稀で棄却上限に達する場合は、`[generation]` の `state_generator = "generators::state"` で構成的な状態生成器を指定できる。パスは対象 Rust ライブラリのルートからの相対指定とし、`crate::` は省略する。対象ライブラリの公開関数は引数を取らず、`proptest::strategy::Strategy<Value = State>` を実装する値を返す。ライブラリの通常依存に `proptest` を追加し、設定後に `lean-bridge gen-tests` を実行する。

生成器はランダム実行時に使う。`auto` がランダム実行を選んだ場合も含む。生成した状態の `validate` と `inv` は従来どおり Lean 側で確認する。`[generation.ranges]` は既定の生成器、全列挙とその切り替え条件、および網羅率の分母を定義する。独自の状態生成器が返す値の範囲は、その関数が決める。回帰例と `replay` は保存された入力を使う。

| コマンド | 契約 |
|---|---|
| lean-bridge init --lean-version VERSION | 対応確認済みの正確なLean版を固定。既存プロジェクトは保護 |
| lean-bridge sync [--check] | Rust抽出、Lean生成、差分表示。checkでは書き込まない |
| lean-bridge gen-tests [--check] | IRと固定したLean APIからテスト生成。証明の成功はverifyで判定 |
| lean-bridge verify --format json | 両check、Lakeビルド、監査、Rustテストビルド、実行、件数検査を順次実施 |
| lean-bridge verify --format junit | 同じ検証を実行し、各ゲートの結果を JUnit XML として標準出力に書く |
| lean-bridge replay FILE | 同期・監査後、保存した単一入力またはイベント列を実行。解消済みなら成功 |
| lean-bridge lean-repro FILE | 保存した反例を Lean の `#eval` で調べるコードを標準出力に書く |

verifyは生成ソースと手書きファイルを変更しない。ビルド成果物とレポートの出力は許可する。未証明を許可するオプションは設けない。開発中はsync、gen-tests、個別のLakeターゲットを使える。

Rustは `cargo test --locked --test lean_bridge_generated --no-run` でまずコンパイルする。取得したテスト実行ファイルを実行し、対象IDと実行IDが一致する新規完了記録を必須とする。通常のcargo testでオラクルが未設定の場合は明示的な案内付きで失敗させる。導入時に既存CIでの影響を明記する。

| 終了値 | 分類 |
|---:|---|
| 0 | 指定コマンド成功。verifyでは全ゲート通過 |
| 1 | 生成物ドリフト |
| 2 | Leanビルド、必須命題、公理監査の失敗 |
| 3 | 結果不一致、事後条件違反、捕捉したpanic、固定例との不一致 |
| 4 | 設定、対象構文、回帰入力の不備 |
| 5 | Rustテストのコンパイル失敗 |
| 6 | ツール欠落、通信・実行障害、監査結果や完了記録の欠落 |
| 7 | 棄却過多、実行0件、必要な有効件数の不足 |

最初に失敗した段階の終了値を返す。明示的に記録された反例は件数不足より優先。JSONモードはstdoutに単一オブジェクト、ログはstderr。未実行段階はskippedと記録する。以下は反例レポートの主要項目の抜粋。

```json
{
  "schema_version": 1, "target": "Counter", "exit_code": 3,
  "stage": "fixtures", "code": "RESULT_TAG_MISMATCH",
  "input": {"state":{"count":"3"},"event":{"tag":"Inc"}},
  "expected": {"err":{"tag":"Full"}}, "actual": {"ok":{"count":"0"}},
  "replay_file": "target/lean-bridge/run-17/case.json"
}
```

診断には可能な限りソース相対パス、行・列、理由、修正候補を付与する。成功時も証明名、公理集合、固定例数、有効件数、棄却数、イベント別・結果別件数、所要時間と再現情報を出す。CIの定常ジョブは固定seed、夜間はseedを変えて記録する。

### Compare verification reports

```sh
lean-bridge verify --format json > current.json
lean-bridge verify diff baseline.json current.json --format json
```

The comparison command only reads the two saved JSON files. Use the default
human output for review or `--format json` for CI. It accepts single-target
reports and aggregate reports produced by `verify --format json`, and matches
them by target ID. Added and removed targets appear explicitly.

The output shows the verdict and each verification stage, counterexamples,
elapsed time, observed coverage, untested counts, and changed input hashes.
Comparisons require matching configuration, fixture, Lean model and proof
hashes, IR, seed and RNG. Coverage also requires completed successful runs
with matching input ranges, execution modes and a known, equal, nonzero
denominator for each metric. Missing information is null. The output
records a reason when it cannot rate a comparison. The configuration hash
covers the whole file, so even a change to ordering in that file can make
a comparison conservative. Reordering unchanged report entries has no effect.
Changes to Rust implementation are displayed separately as source hash changes.
Timings are observations and do not trigger a regression.

Exit 3 means the comparison found a regression under matching conditions
(a new failed verification, added or changed counterexample, or decreased
coverage). Exit 4 means a report could not be read or validated. Exit 0 means
the comparison ran and found no comparable regression. CI can separately
require `verify` to pass and inspect the comparison's reasons when it needs
matched conditions. Save the original `verify` exit code when capturing JSON.

## 9. リリース判定と段階計画

| ID | 試験 | 合格基準 |
|---|---|---|
| A01 | 正常カウンタ | 2命題、固定8件、ランダム有効1,000件が成功 |
| A02 | 第3節の4変異 | 各変異で終了3。全件比較時は表の件数に一致 |
| A03 | 証明削除、Trueへの置換、補題経由のsorry、独自公理 | 個別に終了2。コメント中のsorryは許容 |
| A04 | 型の変更、生成物本文だけの変更、古い生成物の残存 | verifyは終了1。手書きファイルのハッシュは不変 |
| A05 | Rust本体のみの変異 | syncは差分なし。verifyは実行して終了3 |
| A06 | u64最大値、2の53乗の前後、範囲外、誤ったタグ | 正常値は往復一致。不正な通信は終了6 |
| A07 | 無効入力のみを生成、テスト0件、古い完了記録のみ | 順に7、明示的な0件は7、記録欠落は6 |
| A08 | 反例の保存と再実行 | 同一版で同じ分類を再現。修正後は終了0 |
| A09 | 再生成と環境差 | 固定版でLinuxとmacOSの出力が一致。同一内容ならmtime維持 |
| A10 | 非公開型、非対応参照、通信停止、Rustビルド失敗 | 抽出可能な違反は4、通信停止は6、コンパイル失敗は5 |

**Phase 0 — 技術検証**　カウンタで1往復、型検査、間接公理の検出、Rust統合テストの起動を通す。Rust 1.80は互換性の候補。依存クレートと固定Lean版を実測し、最小Rust版と対応版を公開する。プロセス起動、ビルド、1,000件の評価、縮小時間を別々に計測する。

**Phase 1 — MVP**　A01〜A10を必須化。上記1対象のbridge、JSONレポート、replayを提供する。1,000件は初期設定であり、保証水準を示す統計値ではない。

**Phase 2 — 適用範囲の拡張**　複数対象、Option、符号付き整数、長さ制限付きコレクション、構成的な状態生成、イベント列と列の縮小、JUnit XML、Lean用再現コードを追加する。イベント列ではエラー後の継続規則を事前に定義する。

**Phase 3 — 高速化**　計測で通信が支配的ならバッチ化を先に評価する。変換器を導入する場合は型付きの限定式IRを定義し、未対応式を拒否する。各演算の境界値とランダム入力でLeanとの対照試験を行う。対照試験の成功だけで変換の正しさを証明済みとは扱わない。

### 任意の式変換と保証範囲

`transpile` は、固定した Lean 4.34.1 で elaboration 済みの公開定義から型付き式を抽出する。
対応範囲は具体的な `UInt8` と `Bool` の引数・戻り値、定数、加減乗算、論理演算、条件式とする。
対応しない定義と式はエラーを返す。参照定義と生成してコンパイルした Rust 関数に同一の境界値と固定 seed の乱数入力を与え、対照試験の一致を求める。
対照試験の成功が示す範囲は実行した入力に限る。変換の正しさを形式的に証明する機能は提供しない。

## 10. 設計根拠と検証状況

- [Lean — Validating a Lean Proof](https://lean-lang.org/doc/reference/latest/find/?domain=Verso.Genre.Manual.section&name=The-Lean-Language-Reference--Validating-a-Lean-Proof--The-Blue-Double-Check-Marks--Significance) は公理依存と証明の信頼範囲を確認する際の参照先。
- [Lean — ImplementedByAttr](https://lean-lang.org/doc/api/Lean/Compiler/ImplementedByAttr.html) は証明用の定義と実行実装が異なり得る理由を示す。
- [Cargo Targets](https://doc.rust-lang.org/cargo/reference/cargo-targets.html) と [Rust Reference — Trait Implementation Coherence](https://doc.rust-lang.org/reference/items/implementations.html#trait-implementation-coherence) は統合テストとトレイト実装の制約を確認する参照先。
- [syn](https://docs.rs/syn/latest/syn/) と [proptest Config](https://docs.rs/proptest/latest/proptest/test_runner/struct.Config.html) は構文抽出、棄却・縮小・乱数設定の参照先。

本書は設計案。第3節の不一致件数は独立したPythonの全列挙で照合した。Rust・Leanのコードは実装時の契約を示す例で、コンパイル、証明、性能、対応バージョンの実機確認はPhase 0の課題として残る。
