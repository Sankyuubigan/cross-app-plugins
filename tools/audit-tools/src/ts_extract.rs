//! TS/JS-экстрактор на oxc (ТЗ v2.1 §4.3.2): defs + resolved refs intra-file,
//! module_record для импортов/экспортов, `invoke("plugin:name|cmd")`, dynamic
//! import / require — hazard. Generated-файлы сюда вообще не попадают
//! (классифицируются на этапе 1 и не доказывают живость).

use crate::ir::*;
use crate::model::Span;
use oxc_allocator::Allocator;
use oxc_ast::ast::{Argument, Expression};
use oxc_ast::AstKind;
use oxc_parser::Parser;
use oxc_semantic::{SemanticBuilder, SemanticBuilderReturn};
use oxc_span::SourceType;
use oxc_syntax::module_record::ImportImportName;

pub fn extract_ts(rel: &str, source: &str) -> TsFacts {
    let mut facts = TsFacts::default();
    let allocator = Allocator::default();
    let source_type = SourceType::from_path(std::path::Path::new(rel))
        .unwrap_or_else(|_| SourceType::from_path("file.ts").expect("ts"));
    let parsed = Parser::new(&allocator, source, source_type).parse();

    if !parsed.diagnostics.is_empty() {
        let first = parsed.diagnostics.first().map(|d| d.message.clone()).unwrap_or_default();
        facts.parse_error = Some(format!("{rel}: {first} ({} diagnostic[s])", parsed.diagnostics.len()));
        if parsed.fatal_error {
            return facts;
        }
    }

    let lines = LineIndex::new(source);
    let SemanticBuilderReturn { semantic, .. } = SemanticBuilder::new()
        .with_build_nodes(true)
        .build(&parsed.program);

    facts.exports = parsed
        .module_record
        .exported_bindings
        .keys()
        .map(|k| k.as_str().to_string())
        .collect();
    facts.exports.sort();
    facts.exports.dedup();
    collect_imports(rel, &parsed.module_record, &semantic, &mut facts, &lines);
    collect_defs(rel, &parsed.module_record, &semantic, &mut facts, &lines);
    collect_calls(rel, &semantic, &mut facts, &lines);

    for import in parsed.module_record.dynamic_imports.iter() {
        facts.hazards.push(Hazard {
            kind: HazardKind::DynamicImport,
            detail: "dynamic import(): спецификатор не статичен".to_string(),
            span: lines.span(rel, import.span),
        });
    }

    facts.imports.sort_by(|a, b| a.span.start_line.cmp(&b.span.start_line));
    facts.defs.sort_by(|a, b| (a.span.start_line, &a.name).cmp(&(b.span.start_line, &b.name)));
    facts.invokes.sort_by(|a, b| a.span.start_line.cmp(&b.span.start_line));
    facts
}

fn collect_imports(
    rel: &str,
    module_record: &oxc_syntax::module_record::ModuleRecord,
    semantic: &oxc_semantic::Semantic,
    facts: &mut TsFacts,
    lines: &LineIndex,
) {
    let scoping = semantic.scoping();
    for entry in module_record.import_entries.iter() {
        let imported = match &entry.import_name {
            ImportImportName::Name(name) => TsImported::Named(name.name.as_str().to_string()),
            ImportImportName::NamespaceObject => TsImported::Namespace,
            ImportImportName::Default(_) => TsImported::Default,
        };
        let local = entry.local_name.name.as_str().to_string();
        // Импорт жив, только если локальное имя реально используется в файле:
        // `import { x } from "./dead"` сам по себе x не спасает.
        let mut used = false;
        if !entry.is_type {
            for symbol_id in scoping.symbol_ids() {
                if scoping.symbol_name(symbol_id) == local
                    && semantic.symbol_references(symbol_id).next().is_some()
                {
                    used = true;
                    break;
                }
            }
        }
        facts.imports.push(TsImport {
            module: entry.module_request.name.as_str().to_string(),
            imported,
            local,
            span: lines.span(rel, entry.statement_span),
            is_type: entry.is_type,
            used,
        });
    }
    // Side-effect импорты (`import './web-components'`) не дают import_entries,
    // но их файл обязан оживать: берём запросы модулей из requested_modules.
    let with_entries: std::collections::BTreeSet<&str> = module_record
        .import_entries
        .iter()
        .map(|e| e.module_request.name.as_str())
        .collect();
    for (module, requests) in &module_record.requested_modules {
        let name = module.as_str();
        if with_entries.contains(name) {
            continue;
        }
        let Some(req) = requests.iter().find(|r| r.is_import && !r.is_type) else {
            continue;
        };
        facts.imports.push(TsImport {
            module: name.to_string(),
            imported: TsImported::Namespace,
            local: String::new(),
            span: lines.span(rel, req.statement_span),
            is_type: false,
            used: true,
        });
    }
}

fn collect_defs(
    rel: &str,
    module_record: &oxc_syntax::module_record::ModuleRecord,
    semantic: &oxc_semantic::Semantic,
    facts: &mut TsFacts,
    lines: &LineIndex,
) {
    let scoping = semantic.scoping();
    let exported: std::collections::BTreeSet<String> = module_record
        .exported_bindings
        .keys()
        .map(|k| k.as_str().to_string())
        .collect();

    for symbol_id in scoping.symbol_ids() {
        let decl = semantic.symbol_declaration(symbol_id);
        let kind = match decl.kind() {
            AstKind::Function(_) => TsDefKind::Function,
            AstKind::Class(_) => TsDefKind::Class,
            AstKind::VariableDeclarator(_) => TsDefKind::Variable,
            AstKind::TSInterfaceDeclaration(_) => TsDefKind::Interface,
            AstKind::TSTypeAliasDeclaration(_) => TsDefKind::TypeAlias,
            AstKind::TSEnumDeclaration(_) => TsDefKind::Enum,
            _ => continue,
        };
        let name = scoping.symbol_name(symbol_id).to_string();
        // Строки инициализатора: `HIDDEN_ROUTERS = new Set(["9router"])` → ["9router"].
        let strings = match decl.kind() {
            AstKind::VariableDeclarator(declarator) => declarator
                .init
                .as_ref()
                .map(|init| collect_expr_strings(init))
                .unwrap_or_default(),
            _ => Vec::new(),
        };
        facts.defs.push(TsDef {
            exported: exported.contains(&name),
            name,
            span: lines.span(rel, scoping.symbol_span(symbol_id)),
            kind,
            strings,
        });
    }
}

/// Строковые литералы внутри инициализатора (в т.ч. `Set([...])`, ключи объектов).
fn collect_expr_strings(expr: &Expression) -> Vec<String> {
    let mut out = Vec::new();
    push_expr_strings(expr, &mut out);
    out
}

fn push_expr_strings(expr: &Expression, out: &mut Vec<String>) {
    match expr {
        Expression::StringLiteral(literal) => out.push(literal.value.as_str().to_string()),
        Expression::ArrayExpression(array) => {
            for element in &array.elements {
                if let Some(expr) = element.as_expression() {
                    push_expr_strings(expr, out);
                }
            }
        }
        Expression::ObjectExpression(object) => {
            for property in &object.properties {
                if let oxc_ast::ast::ObjectPropertyKind::ObjectProperty(property) = property {
                    if let oxc_ast::ast::PropertyKey::StaticIdentifier(ident) = &property.key {
                        out.push(ident.name.as_str().to_string());
                    }
                    push_expr_strings(&property.value, out);
                }
            }
        }
        Expression::CallExpression(call) => {
            for argument in &call.arguments {
                push_argument_strings(argument, out);
            }
        }
        Expression::NewExpression(new_expr) => {
            for argument in &new_expr.arguments {
                push_argument_strings(argument, out);
            }
        }
        Expression::ParenthesizedExpression(paren) => push_expr_strings(&paren.expression, out),
        Expression::TSAsExpression(as_expr) => push_expr_strings(&as_expr.expression, out),
        Expression::TSSatisfiesExpression(satisfies) => {
            push_expr_strings(&satisfies.expression, out)
        }
        _ => {}
    }
}

fn push_argument_strings(argument: &Argument, out: &mut Vec<String>) {
    match argument {
        Argument::StringLiteral(literal) => out.push(literal.value.as_str().to_string()),
        Argument::ArrayExpression(array) => {
            for element in &array.elements {
                if let Some(expr) = element.as_expression() {
                    push_expr_strings(expr, out);
                }
            }
        }
        Argument::ObjectExpression(object) => {
            for property in &object.properties {
                if let oxc_ast::ast::ObjectPropertyKind::ObjectProperty(property) = property {
                    if let oxc_ast::ast::PropertyKey::StaticIdentifier(ident) = &property.key {
                        out.push(ident.name.as_str().to_string());
                    }
                    push_expr_strings(&property.value, out);
                }
            }
        }
        _ => {}
    }
}

fn collect_calls(rel: &str, semantic: &oxc_semantic::Semantic, facts: &mut TsFacts, lines: &LineIndex) {
    for node in semantic.nodes().iter() {
        let AstKind::CallExpression(call) = node.kind() else {
            continue;
        };
        let callee = match &call.callee {
            Expression::Identifier(ident) => ident.name.as_str(),
            _ => continue,
        };
        match callee {
            "invoke" => match call.arguments.first() {
                Some(Argument::StringLiteral(literal)) => {
                    let value = literal.value.as_str();
                    facts.invokes.push(InvokeCall {
                        plugin: value.split('|').next().and_then(|plugin| {
                            plugin.split_once(':').map(|(_, name)| name.to_string())
                        }),
                        command: value.rsplit('|').next().unwrap_or(value).to_string(),
                        span: lines.span(rel, call.span),
                    });
                }
                Some(Argument::TemplateLiteral(_)) => {
                    facts.hazards.push(Hazard {
                        kind: HazardKind::Unresolved,
                        detail: "invoke() с template literal: команда не статична".to_string(),
                        span: lines.span(rel, call.span),
                    });
                }
                _ => facts.hazards.push(Hazard {
                    kind: HazardKind::Unresolved,
                    detail: "invoke() без статической команды".to_string(),
                    span: lines.span(rel, call.span),
                }),
            },
            "require" => {
                if !matches!(call.arguments.first(), Some(Argument::StringLiteral(_))) {
                    facts.hazards.push(Hazard {
                        kind: HazardKind::DynamicImport,
                        detail: "require() с не-литеральным аргументом".to_string(),
                        span: lines.span(rel, call.span),
                    });
                }
            }
            _ => {}
        }
    }
}

/// Смещение → номер строки (1-based) без внешних крейтов.
struct LineIndex {
    starts: Vec<u32>,
}

impl LineIndex {
    fn new(source: &str) -> Self {
        let mut starts = vec![0];
        for (offset, byte) in source.bytes().enumerate() {
            if byte == b'\n' {
                starts.push(offset as u32 + 1);
            }
        }
        Self { starts }
    }

    fn span(&self, file: &str, span: oxc_span::Span) -> Span {
        let start = self.line_of(span.start);
        let end = self.line_of(span.end.saturating_sub(1).max(span.start));
        Span::new(file.to_string(), start, end)
    }

    fn line_of(&self, offset: u32) -> u32 {
        self.starts.partition_point(|&start| start <= offset) as u32
    }
}