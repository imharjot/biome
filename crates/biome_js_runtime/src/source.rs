use biome_analyze::{AnalysisFilter, AnalyzerOptions, ControlFlow, Never, RuleFilter};
use biome_diagnostics::{Error, PrintDescription};
use biome_js_parser::JsParserOptions;
use biome_languages::JsFileSource;
use biome_resolver::FsWithResolverProxy;
use boa_engine::{JsNativeError, JsResult};
use camino::Utf8Path;
use std::ops::Range;
use std::slice;
use std::sync::{Arc, OnceLock, Weak};

#[salsa::db]
struct PluginDb {
    storage: salsa::Storage<Self>,
}

#[salsa::db]
impl salsa::Database for PluginDb {}

/// Shares TypeScript queries across the execution contexts of one plugin.
#[derive(Default)]
pub struct JsModuleCache {
    storage: OnceLock<salsa::StorageHandle<PluginDb>>,
}

#[salsa::interned]
struct TypeScriptModule {
    source: String,
    source_type: JsFileSource,
}

#[salsa::tracked(returns(clone))]
fn stripped_source<'db>(
    db: &'db dyn salsa::Database,
    module: TypeScriptModule<'db>,
) -> Result<Arc<str>, String> {
    strip_types(module.source(db), *module.source_type(db))
        .map(Arc::from)
        .map_err(|errors| {
            errors
                .iter()
                .map(|error| PrintDescription(error).to_string())
                .collect::<Vec<_>>()
                .join("\n")
        })
}

impl JsModuleCache {
    fn strip(&self, source: String, source_type: JsFileSource) -> Result<Arc<str>, String> {
        let db = PluginDb {
            storage: self
                .storage
                .get_or_init(Default::default)
                .clone()
                .into_storage(),
        };
        stripped_source(&db, TypeScriptModule::new(&db, source, source_type))
    }
}

pub(crate) enum ModuleSource {
    JavaScript(String),
    Stripped(Arc<str>),
}

impl ModuleSource {
    pub(crate) fn as_bytes(&self) -> &[u8] {
        match self {
            Self::JavaScript(source) => source.as_bytes(),
            Self::Stripped(source) => source.as_bytes(),
        }
    }
}

/// Reads the ECMAScript source at `path`, erasing TypeScript syntax.
/// Constructs that generate runtime code, such as `enum` and `namespace`, are errors.
pub(crate) fn read_module_source(
    fs: &dyn FsWithResolverProxy,
    path: &Utf8Path,
    cache: &Weak<JsModuleCache>,
) -> JsResult<ModuleSource> {
    // Workers can observe edits between loads, so only memoize the pure transformation.
    let source = fs.read_file_from_path(path).map_err(|err| {
        JsNativeError::error().with_message(format!("Failed to read {path}: {err}"))
    })?;
    let source_type = JsFileSource::try_from(path).unwrap_or_else(|_| JsFileSource::js_module());
    if !source_type.is_typescript() {
        return Ok(ModuleSource::JavaScript(source));
    }

    let cache = cache.upgrade().unwrap_or_default();
    let stripped = cache
        .strip(source, source_type)
        .map_err(|message| JsNativeError::syntax().with_message(format!("{path}: {message}")))?;
    Ok(ModuleSource::Stripped(stripped))
}

/// Erases the TypeScript-only syntax of `source` by running the `stripTypes` transformation.
///
/// The output has the same length as the input: erased syntax is replaced with whitespace, so
/// positions are preserved and the module needs no source map.
fn strip_types(source: &str, source_type: JsFileSource) -> Result<String, Vec<Error>> {
    let parsed = biome_js_parser::parse(source, source_type, JsParserOptions::default());
    if parsed.has_errors() {
        return Err(parsed
            .into_diagnostics()
            .into_iter()
            .map(Error::from)
            .collect());
    }

    let rule = RuleFilter::Rule("transformations", "stripTypes");
    let filter = AnalysisFilter {
        enabled_rules: Some(slice::from_ref(&rule)),
        ..AnalysisFilter::default()
    };

    let mut output = source.as_bytes().to_vec();
    let mut errors = Vec::new();

    let (_, analyzer_errors) = biome_js_transform::transform(
        &parsed.tree(),
        filter,
        &AnalyzerOptions::default(),
        source_type,
        |signal| {
            if let Some(diagnostic) = signal.diagnostic() {
                errors.push(Error::from(diagnostic));
            }

            for transformation in signal.transformations() {
                // Apply only changed bytes so overlapping edits to a token's
                // text and trivia cannot undo each other.
                for (range, replacement) in transformation.mutation.token_replacements() {
                    let bytes = &mut output[Range::<usize>::from(range)];
                    for ((byte, original), stripped) in bytes
                        .iter_mut()
                        .zip(source[range].bytes())
                        .zip(replacement.bytes())
                    {
                        if stripped != original {
                            *byte = stripped;
                        }
                    }
                }
            }

            ControlFlow::<Never>::Continue(())
        },
    );

    errors.extend(analyzer_errors);

    if !errors.is_empty() {
        return Err(errors);
    }

    Ok(String::from_utf8(output).expect("erasing types must keep the source valid UTF-8"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workers_share_only_unchanged_typescript() {
        let cache = JsModuleCache::default();
        let source = "const a: number = 1;";
        let initial = cache.strip(source.into(), JsFileSource::ts()).unwrap();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let loaded = cache.strip(source.into(), JsFileSource::ts()).unwrap();
                assert!(Arc::ptr_eq(&initial, &loaded));
            });
        });
        let changed = cache
            .strip("const a: number = 2;".into(), JsFileSource::ts())
            .unwrap();
        assert_eq!(changed.as_ref(), "const a         = 2;");
        assert!(cache.strip("enum E {}".into(), JsFileSource::ts()).is_err());
    }

    #[test]
    fn strip_types_erases_every_type() {
        let source = "type A = number;\nfunction f(a: A): A {\n  return a as A;\n}\n";

        let stripped = strip_types(source, JsFileSource::ts()).expect("types are erasable");

        assert_eq!(
            stripped,
            "                \nfunction f(a   )    {\n  return a     ;\n}\n"
        );
        assert_eq!(stripped.len(), source.len());
    }

    #[test]
    fn strip_types_preserves_byte_offsets_and_line_breaks() {
        let source = concat!(
            "import { type 型, f } from 'm';\r\n",
            "export interface 型 {\r\n\t名前: string;\r\n}\r\n",
            "abstract class Café { abstract a(): 型; b: 型 = f<型>(); }\n",
            "function 選ぶ<T>(this: 型, 値?: T): T {\n",
            "  const 字: /* 型 */ T = 値! as T;\n",
            "  return 字 satisfies T;\n",
            "}\n",
            "選ぶ<string>('é');\n",
        );
        let stripped = strip_types(source, JsFileSource::ts()).unwrap();
        assert_eq!(
            stripped,
            concat!(
                "import {           f } from 'm';\r\n",
                "                      \r\n                \r\n \r\n",
                "         class Café {                    b      = f     (); }\n",
                "function 選ぶ   (           値    )    {\n",
                "  const 字              = 値      ;\n",
                "  return 字            ;\n",
                "}\n",
                "選ぶ        ('é');\n",
            )
        );
        assert_eq!(stripped.len(), source.len());
    }

    #[test]
    fn strip_types_erases_adjacent_assertions_and_comments() {
        let source = "const a = <T>\n  /* left */ x! /* c */ as A /* d */ as B;";
        let stripped = strip_types(source, JsFileSource::ts()).unwrap();
        assert_eq!(
            stripped,
            "const a =    \n             x                           ;"
        );
    }

    #[test]
    fn strip_types_erases_chained_assertions() {
        let source = "const a = <A> /* 型 */ <B>x! as C as D;";
        let stripped = strip_types(source, JsFileSource::ts()).unwrap();
        assert_eq!(stripped, "const a =                  x           ;");
    }

    #[test]
    fn strip_types_reports_syntax_generating_runtime_code() {
        let errors = strip_types("enum Foo { Lorem }\nnamespace Bar {}", JsFileSource::ts())
            .expect_err("enum and namespace can't be erased");

        assert_eq!(
            errors
                .iter()
                .map(|error| PrintDescription(error).to_string())
                .collect::<Vec<_>>(),
            [
                "enum declarations cannot be stripped because they generate runtime code.",
                "namespace and module declarations cannot be stripped because they generate runtime code."
            ]
        );
    }
}
