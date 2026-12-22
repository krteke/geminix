use super::symbols;

fn outline(source: &str) -> Vec<String> {
    symbols(source)
        .into_iter()
        .map(|symbol| symbol.outline(false))
        .collect()
}

#[test]
fn top_level_types_functions_and_precise_keyword_lines() {
    let source = "// 顶层声明\nexport\ninterface 属性<T extends { id: string }> extends Base<T> {\n  name: string\n}\nexport type Result<T> = { value: T; error?: string } | null\nconst enum Mode { A, B }\nexport default async function\n加载<T>(\n  id: T,\n): Promise<{ value: T }> {\n  function hidden() {}\n  return { value: id };\n}\n";
    assert_eq!(
        outline(source),
        vec![
            "L3 export interface 属性<T extends { id: string }> extends Base<T>",
            "L6 export type Result<T> = { value: T; error?: string } | null",
            "L7 const enum Mode",
            "L8 export default async function 加载<T>(id: T,): Promise<{ value: T }>",
        ]
    );
}

#[test]
fn comments_strings_templates_and_regex_cannot_forge_declarations() {
    let source = r#"/*
export interface Fake {}
function nope() {}
*/
const text = "export const lie = () => {}";
const escaped = 'it\'s function nope() {}';
const template = `原文
export class Fake {}
${ /[{}]/.test("}") ? `${(() => { function hidden() {} })()}` : "" }
export function lie() {}
`;
const pattern = /[{}\/]+function fake\(\)\{\}/g;
const another = /export const nope = \(\) => \{\}/;
// function ghost() {}
export function 真正(): { ok: boolean } { return { ok: true }; }
"#;
    assert_eq!(
        outline(source),
        vec!["L15 export function 真正(): { ok: boolean }"]
    );
}

#[test]
fn jsx_text_attributes_fragments_and_expression_bodies_are_opaque() {
    let source = r#"const view = <>
  <Widget title="function fake() {}" data-value={/}/.test("}")}>
export function fake() {}
{(() => { function notTopLevel() {} return <span>{`text ${"}"}`}</span>; })()}
<div>class 假声明 {}</div>
  </Widget>
</>
export const View = (props: Props) => (
  <section onClick={() => { function nested() {} }}>
interface Fake {}
{props.items.map(item => <span key={item}>{item}</span>)}
  </section>
)
export function after() {}
"#;
    assert_eq!(
        outline(source),
        vec![
            "L8 export const View = (props: Props) =>",
            "L14 export function after()",
        ]
    );
}

#[test]
fn generic_arrows_multiline_params_and_object_returns() {
    let source = r#"export const identity = <T,>(value: T): T => value
export const pick = async <T extends { id: string }, U = Map<string, T>>(
  value: T,
  fallback: U,
): Promise<{ value: T; fallback: U }> => ({ value, fallback })
export const union = (value: string): { kind: "yes" } | { kind: "no" } => ({ kind: "yes" })
export const conditional = <T,>(x: T): T extends string ? { a: T } : { b: T } => x as any
function mapped<T>(): { [K in keyof T]: T[K] } { throw new Error() }
"#;
    assert_eq!(
        outline(source),
        vec![
            "L1 export const identity = <T,>(value: T): T =>",
            "L2 export const pick = async <T extends { id: string }, U = Map<string, T>>(value: T, fallback: U,): Promise<{ value: T; fallback: U }> =>",
            "L6 export const union = (value: string): { kind: \"yes\" } | { kind: \"no\" } =>",
            "L7 export const conditional = <T,>(x: T): T extends string? { a: T }: { b: T } =>",
            "L8 function mapped<T>(): { [K in keyof T]: T[K] }",
        ]
    );
}

#[test]
fn function_expressions_and_react_wrappers() {
    let source = r#"export const plain = function named<T>(value: T): { value: T } { return { value }; };
export const Async = async function(props: Props) { return <div />; }
export const Card = React.memo<Props>(
  ({ title }: Props): JSX.Element => <article>{title}</article>,
  (a, b) => { function comparatorLocal() {} return a === b; }
);
export const Input = memo(forwardRef<HTMLInputElement, Props>(function Input(props, ref) {
  class Hidden {}
  return <input ref={ref} />;
}));
export const Ref = React.forwardRef<HTMLDivElement, Props>((props, ref) => <div ref={ref} />)
export const Existing = memo(Card, () => { function hidden() {} return true; })
const Local = () => <div />
export const notCallable = run(() => { function hidden() {} });
"#;
    assert_eq!(
        outline(source),
        vec![
            "L1 export const plain = function named<T>(value: T): { value: T }",
            "L2 export const Async = async function(props: Props)",
            "L3 export const Card = React.memo<Props>(({ title }: Props): JSX.Element => …)",
            "L7 export const Input = memo(forwardRef<HTMLInputElement, Props>(function Input(props, ref) …))",
            "L11 export const Ref = React.forwardRef<HTMLDivElement, Props>((props, ref) => …)",
            "L12 export const Existing = memo(Card)",
        ]
    );
}

#[test]
fn class_direct_methods_overloads_decorators_and_callable_fields() {
    let source = r#"@sealed({ callback: () => { function hidden() {} } })
export abstract class Store<T extends { id: string }> extends Base<T> {
  value: T
  constructor(private initial: T) { function hidden() {} }
  @trace("load")
  public async load<U>(
key: U,
  ): Promise<{ value: T }> { return { value: this.value }; }
  protected abstract transform(value: T): { value: T }
  get current(): T { return this.value }
  set current(value: T) { this.value = value }
  *entries(): IterableIterator<T> { yield this.value; }
  #privateMethod(): void {}
  [Symbol.iterator](): Iterator<T> { return this.entries(); }
  static { class Hidden {} function hidden() {} }
  callback = (value: T): { ok: boolean } => ({ ok: true })
  object = { nested() { function hidden() {} } }
  get(): string { return "get"; }
  static create(value: string): Store<string>;
  static create(value: unknown): Store<any> { return new Store(value); }
}
function outside() {}
"#;
    assert_eq!(
        outline(source),
        vec![
            "L2 export abstract class Store<T extends { id: string }> extends Base<T>",
            "L4 constructor(private initial: T)",
            "L6 public async load<U>(key: U,): Promise<{ value: T }>",
            "L9 protected abstract transform(value: T): { value: T }",
            "L10 get current(): T",
            "L11 set current(value: T)",
            "L12 *entries(): IterableIterator<T>",
            "L13 #privateMethod(): void",
            "L14 [Symbol.iterator](): Iterator<T>",
            "L16 callback = (value: T): { ok: boolean } =>",
            "L18 get(): string",
            "L19 static create(value: string): Store<string>",
            "L20 static create(value: unknown): Store<any>",
            "L22 function outside()",
        ]
    );
}

#[test]
fn unexported_initializers_blocks_and_control_flow_do_not_leak() {
    let source = r#"const one =
function notTopLevel() { function nested() {} }
const two =
async function alsoNotTopLevel() {}
const object = { method() { class Hidden {} } }
if (ok)
  function conditional() {}
else
  function alternative() {}
for (const item of items) { function nested() {} }
while (ok) function hiddenLoop() {}
do { function hiddenDo() {} } while (ok)
try { function hiddenTry() {} } catch (error) { class Hidden {} } finally { function hiddenFinally() {} }
label: { function hiddenLabel() {} }
namespace Internal { export function hiddenNamespace() {} }
export function visible() {}
"#;
    assert_eq!(outline(source), vec!["L16 export function visible()"]);
}

#[test]
fn semicolonless_declarations_and_multiple_const_bindings() {
    let source = r#"import type { Props } from "./props"
export type Handler = (props: Props) => { ok: boolean }
export interface A { x: number } export class B { run() {} }
export const first = () => ({ a: 1 }), second = <T,>(x: T) => x, ordinary = 42
export const third: (x: string) => { size: number } = x => ({ size: x.length })
function overload(x: string): { ok: true };
function overload(x: unknown): { ok: boolean } { return { ok: true } }
"#;
    assert_eq!(
        outline(source),
        vec![
            "L2 export type Handler = (props: Props) => { ok: boolean }",
            "L3 export interface A",
            "L3 export class B",
            "L3 run()",
            "L4 export const first = () =>",
            "L4 export const second = <T,>(x: T) =>",
            "L5 export const third: (x: string) => { size: number } = x =>",
            "L6 function overload(x: string): { ok: true }",
            "L7 function overload(x: unknown): { ok: boolean }",
        ]
    );
}

#[test]
fn function_return_types_and_predicates_are_not_bodies() {
    let source = r#"function factory(): (x: string) => { value: string } { return x => ({ value: x }); }
function check(x: unknown): x is { id: string } { return true; }
function assert(x: unknown): asserts x is { id: string } { }
export const factoryArrow = (): () => { value: string } => () => ({ value: "a" })
export const grouped = ((x: string) => x)
export const Parenthesized = memo(((props: Props) => <div />))
"#;
    assert_eq!(
        outline(source),
        vec![
            "L1 function factory(): (x: string) => { value: string }",
            "L2 function check(x: unknown): x is { id: string }",
            "L3 function assert(x: unknown): asserts x is { id: string }",
            "L4 export const factoryArrow = (): () => { value: string } =>",
            "L5 export const grouped = ((x: string) => …)",
            "L6 export const Parenthesized = memo(((props: Props) => …))",
        ]
    );
}

#[test]
fn regex_control_context_division_and_line_endings() {
    let source = "#!/usr/bin/env node\r\nconst ratio = 10 / 2 / 5\r\nif (ok) /[{}]/.test(value);\r\nexport\r\nasync function 真正() {}\r\nexport const f = (n = /[}]/.test(\"}\")) => n\r\n";
    assert_eq!(
        outline(source),
        vec![
            "L5 export async function 真正()",
            "L6 export const f = (n = /[}]/.test(\"}\")) =>",
        ]
    );
    assert_eq!(
        outline("// 注释\rexport type 中文 = string\u{2028}function f() {}"),
        vec!["L2 export type 中文 = string", "L3 function f()",]
    );
}

#[test]
fn split_exports_asi_expressions_and_asserted_components() {
    let source = r#"export
const
  identity = <T>(value: T) => value,
  second = (value: string) => value
export type Value =
  | { value: string }
  | null
console.log("not part of Value")
export const Asserted = ((props: Props) => <div>{props.title}</div>) satisfies React.FC<Props>
export const Cast = React.memo(((props: Props) => <div />) as React.FC<Props>)
export const iife = (() => { function hidden() {} return 1; })()
function after() {}
"#;
    assert_eq!(
        outline(source),
        vec![
            "L2 export const identity = <T>(value: T) =>",
            "L4 export const second = (value: string) =>",
            "L5 export type Value = | { value: string } | null",
            "L9 export const Asserted = ((props: Props) => …)",
            "L10 export const Cast = React.memo(((props: Props) => …))",
            "L12 function after()",
        ]
    );
}

#[test]
fn unbraced_control_statements_after_ordinary_expressions_are_not_top_level() {
    let source = r#"console.log("before")
if (ok)
  function hidden() {}
else if (other)
  function hiddenToo() {}
else
  for (const x of xs)
function hiddenLoop() {}
export const visible = () => 1
"#;
    assert_eq!(outline(source), vec!["L9 export const visible = () =>"]);
}

#[test]
fn incomplete_input_is_bounded_and_does_not_panic() {
    for source in [
        "",
        "// 注释",
        "/* never ends",
        "const x = `never ${ {",
        "const x = 'never\nfunction hidden() {}",
        "const x = (\nfunction hidden() {}",
        "export const",
        "export class C { method(",
        "export type T =",
    ] {
        let _ = outline(source);
    }
    assert!(outline("const x = (\nfunction hidden() {}").is_empty());
    assert!(outline("/* function hidden() {}\nexport class Hidden {}").is_empty());
    let source = format!("export type Long = '{}'", "文".repeat(600));
    let result = outline(&source);
    assert_eq!(result.len(), 1);
    assert_eq!(result[0].strip_prefix("L1 ").unwrap().chars().count(), 500);
    assert!(result[0].ends_with('…'));
}
