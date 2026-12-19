//! The languages the editor knows, and how to tell which one a file is written in.

/// What a buffer is written in. It decides colours, folding, comments and indentation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Language {
    #[default]
    Yaml,
    Json,
    Toml,
    Ini,
    Properties,
    Nginx,
    Apache,
    Shell,
    Php,
    PlainText,
}

/// Columns between tab stops, for drawing tabs and for comparing indentation.
pub const TAB_WIDTH: usize = 4;

impl Language {
    pub const ALL: [Self; 10] = [
        Self::Yaml,
        Self::Json,
        Self::Toml,
        Self::Ini,
        Self::Properties,
        Self::Nginx,
        Self::Apache,
        Self::Shell,
        Self::Php,
        Self::PlainText,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::Yaml => "YAML",
            Self::Json => "JSON",
            Self::Toml => "TOML",
            Self::Ini => "INI",
            Self::Properties => "Properties",
            Self::Nginx => "nginx",
            Self::Apache => "Apache",
            Self::Shell => "Shell",
            Self::Php => "PHP",
            Self::PlainText => "Plain text",
        }
    }

    pub(crate) fn index(self) -> usize {
        Self::ALL
            .iter()
            .position(|language| *language == self)
            .unwrap_or(0)
    }

    pub(crate) fn grammar(self) -> Option<tree_sitter::Language> {
        Some(match self {
            Self::Yaml => tree_sitter_yaml::LANGUAGE.into(),
            Self::Json => tree_sitter_json::LANGUAGE.into(),
            Self::Toml => tree_sitter_toml_ng::LANGUAGE.into(),
            Self::Ini => tree_sitter_ini::LANGUAGE.into(),
            Self::Properties => tree_sitter_properties::LANGUAGE.into(),
            Self::Nginx => tree_sitter_nginx::LANGUAGE.into(),
            Self::Shell => tree_sitter_bash::LANGUAGE.into(),
            Self::Php => tree_sitter_php::LANGUAGE_PHP.into(),
            // No grammar for Apache is published; `crate::apache` reads it line by line.
            Self::Apache | Self::PlainText => return None,
        })
    }

    /// Patterns for colours. Later patterns win where they overlap, so the most specific come
    /// last. The capture names are the variants of [`crate::syntax::Highlight`].
    pub(crate) fn highlights(self) -> &'static str {
        match self {
            Self::Yaml => YAML,
            Self::Json => JSON,
            Self::Toml => TOML,
            Self::Ini => INI,
            Self::Properties => PROPERTIES,
            Self::Nginx => NGINX,
            Self::Shell => SHELL,
            Self::Php => PHP,
            Self::Apache | Self::PlainText => "",
        }
    }

    /// What starts a line comment, for languages that have them.
    pub(crate) fn comment(self) -> Option<&'static str> {
        match self {
            Self::Json | Self::PlainText => None,
            Self::Ini => Some(";"),
            Self::Php => Some("//"),
            _ => Some("#"),
        }
    }

    /// Whether a line ending in an opening bracket starts a block that is indented further.
    pub(crate) fn has_braces(self) -> bool {
        matches!(self, Self::Json | Self::Nginx | Self::Shell | Self::Php)
    }

    /// Whether `[section]` lines group what follows them.
    pub(crate) fn has_sections(self) -> bool {
        matches!(self, Self::Toml | Self::Ini)
    }

    /// Guesses from a file's name first and its contents second. Names are the stronger hint:
    /// a key called `nginx.conf` is nginx even while it is still empty.
    pub fn detect(name: &str, text: &str) -> Self {
        by_name(name)
            .or_else(|| by_content(text))
            .unwrap_or(Self::PlainText)
    }
}

fn by_name(name: &str) -> Option<Language> {
    let name = name.to_ascii_lowercase();
    let extension = name.rsplit_once('.').map(|(_, extension)| extension);
    let language = match extension {
        Some("yaml" | "yml") => Language::Yaml,
        Some("json" | "dockerconfigjson" | "dockercfg") => Language::Json,
        Some("toml") => Language::Toml,
        Some("ini" | "cfg") => Language::Ini,
        Some("properties") => Language::Properties,
        Some("sh" | "bash" | "zsh" | "ksh" | "env") => Language::Shell,
        Some("php" | "phtml") => Language::Php,
        Some("htaccess") => Language::Apache,
        Some("conf") if name.contains("apache") || name.contains("httpd") => Language::Apache,
        Some("pem" | "crt" | "cert" | "key" | "csr" | "txt" | "md") => Language::PlainText,
        Some("conf") if name.contains("nginx") => Language::Nginx,
        _ if name.ends_with("json") => Language::Json,
        _ if name == ".env" || name == "env" => Language::Shell,
        _ if name == "htaccess" => Language::Apache,
        _ if name.contains("nginx") => Language::Nginx,
        _ => return None,
    };
    Some(language)
}

fn by_content(text: &str) -> Option<Language> {
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .take(200)
        .collect();
    let first = *lines.first()?;
    if first.starts_with("<?php") || first.starts_with("#!/usr/bin/env php") {
        return Some(Language::Php);
    }
    if let Some(interpreter) = first.strip_prefix("#!") {
        let shell = ["sh", "bash", "zsh", "ash", "dash", "ksh"]
            .iter()
            .any(|shell| interpreter.split(['/', ' ']).any(|part| part == *shell));
        return Some(if shell {
            Language::Shell
        } else {
            Language::PlainText
        });
    }
    if first.starts_with("-----BEGIN ") {
        return Some(Language::PlainText);
    }
    let code: Vec<&str> = lines
        .iter()
        .copied()
        .filter(|line| !line.starts_with('#') && !line.starts_with(';'))
        .collect();
    let first = *code.first()?;
    if first.starts_with('{') || (first.starts_with('[') && !is_section(first)) {
        return Some(Language::Json);
    }
    let count = |test: &dyn Fn(&str) -> bool| code.iter().filter(|line| test(line)).count();
    let sections = count(&|line| is_section(line));
    let assignments = count(&|line| assignment(line).is_some());
    if sections > 0 && assignments + sections == code.len() {
        let untyped = code
            .iter()
            .filter_map(|line| assignment(line))
            .any(|(_, value)| !is_toml_value(value));
        return Some(if untyped || code.iter().any(|line| line.contains(" : ")) {
            Language::Ini
        } else {
            Language::Toml
        });
    }
    let nginx = count(&|line| {
        let word = line.split_whitespace().next().unwrap_or_default();
        (line.ends_with('{')
            && matches!(
                word,
                "server" | "http" | "events" | "location" | "upstream" | "stream" | "map"
            ))
            || (line.ends_with(';')
                && matches!(
                    word,
                    "listen"
                        | "server_name"
                        | "proxy_pass"
                        | "root"
                        | "worker_processes"
                        | "include"
                        | "error_log"
                        | "access_log"
                        | "add_header"
                ))
    });
    if nginx > 0 && nginx * 5 >= code.len().min(10) {
        return Some(Language::Nginx);
    }
    let apache = count(&|line| {
        let word = line.split_whitespace().next().unwrap_or_default();
        APACHE_DIRECTIVES.contains(&word)
            || [
                "<IfModule",
                "<VirtualHost",
                "<Directory",
                "<Files",
                "<Location",
                "</",
            ]
            .iter()
            .any(|tag| line.starts_with(tag))
    });
    if apache > 0 && apache * 4 >= code.len().min(8) {
        return Some(Language::Apache);
    }
    let shell = count(&|line| {
        let word = line.split_whitespace().next().unwrap_or_default();
        matches!(
            word,
            "set"
                | "echo"
                | "export"
                | "if"
                | "then"
                | "fi"
                | "for"
                | "do"
                | "done"
                | "exec"
                | "cd"
                | "while"
                | "case"
                | "esac"
                | "source"
                | "printf"
                | "local"
        ) || line.starts_with("[ ")
            || line.starts_with("[[ ")
    });
    if shell > 0 && shell * 4 >= code.len().min(8) {
        return Some(Language::Shell);
    }
    let yaml = count(&|line| line.starts_with("- ") || line == "---" || is_yaml_key(line));
    if yaml * 2 > code.len() {
        return Some(Language::Yaml);
    }
    if assignments * 2 > code.len() {
        // `export A=b` and `A=b` read the same to a shell, which also has the better colours.
        let environment = code
            .iter()
            .filter_map(|line| assignment(line))
            .all(|(key, value)| {
                !key.contains(' ')
                    && !value.starts_with(' ')
                    && key.starts_with(|c: char| c.is_ascii_uppercase())
            });
        return Some(if environment {
            Language::Shell
        } else {
            Language::Properties
        });
    }
    None
}

/// Directives that show a file is Apache's, as written there: they are case-sensitive in practice.
const APACHE_DIRECTIVES: &[&str] = &[
    "RewriteEngine",
    "RewriteRule",
    "RewriteCond",
    "RewriteBase",
    "Options",
    "AllowOverride",
    "Require",
    "DirectoryIndex",
    "ErrorDocument",
    "Header",
    "Redirect",
    "RedirectMatch",
    "DocumentRoot",
    "ServerName",
    "ServerAlias",
    "AddType",
    "AddHandler",
    "SetEnv",
    "SetEnvIf",
    "Order",
    "Allow",
    "Deny",
    "AuthType",
    "AuthName",
    "AuthUserFile",
    "ExpiresActive",
    "ExpiresByType",
    "LoadModule",
    "php_value",
    "php_flag",
];

fn is_section(line: &str) -> bool {
    line.starts_with('[')
        && line.ends_with(']')
        && line.len() > 2
        && !line[1..line.len() - 1].contains(['[', ']', '"', ','])
        || line.starts_with("[[") && line.ends_with("]]")
}

/// `key = value` or `key=value`, as written in INI, TOML, properties and environment files.
fn assignment(line: &str) -> Option<(&str, &str)> {
    let (key, value) = line.split_once('=')?;
    let key = key.trim_end();
    let valid = !key.is_empty()
        && key
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | ' ' | '"' | '\''));
    valid.then(|| (key.strip_prefix("export ").unwrap_or(key), value))
}

fn is_toml_value(value: &str) -> bool {
    let value = value.trim();
    value.starts_with(['"', '\'', '[', '{'])
        || matches!(value, "true" | "false")
        || value.parse::<f64>().is_ok()
        || value.replace('_', "").parse::<i64>().is_ok()
        || value.chars().next().is_some_and(|c| c.is_ascii_digit()) && value.contains(['-', ':'])
}

fn is_yaml_key(line: &str) -> bool {
    let Some((key, rest)) = line.split_once(':') else {
        return false;
    };
    !key.is_empty()
        && (rest.is_empty() || rest.starts_with(' '))
        && key
            .trim_matches(['"', '\''])
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | '/'))
}

const YAML: &str = r#"
[(double_quote_scalar) (single_quote_scalar) (block_scalar) (string_scalar)] @string
[(integer_scalar) (float_scalar)] @number
(boolean_scalar) @boolean
(null_scalar) @null
(comment) @comment
[(anchor_name) (alias_name)] @anchor
[(tag) (yaml_directive) (tag_directive) (reserved_directive)] @tag
["," "-" ":" ">" "?" "|" "[" "]" "{" "}" "*" "&" "---" "..."] @punctuation
(block_mapping_pair key: (_) @key)
(flow_pair key: (_) @key)
"#;

const JSON: &str = r#"
(string) @string
(number) @number
[(true) (false)] @boolean
(null) @null
(comment) @comment
["," ":" "[" "]" "{" "}"] @punctuation
(pair key: (_) @key)
"#;

const TOML: &str = r#"
(string) @string
[(integer) (float)] @number
[(offset_date_time) (local_date_time) (local_date) (local_time)] @number
(boolean) @boolean
(comment) @comment
["." "," "=" "[" "]" "[[" "]]" "{" "}"] @punctuation
(pair [(bare_key) (quoted_key) (dotted_key)] @key)
(table [(bare_key) (quoted_key) (dotted_key)] @tag)
(table_array_element [(bare_key) (quoted_key) (dotted_key)] @tag)
"#;

const INI: &str = r#"
(setting_value) @string
(comment) @comment
["[" "]" "="] @punctuation
(setting (setting_name) @key)
(section_name (text) @tag)
"#;

const PROPERTIES: &str = r#"
(value) @string
(index) @number
(comment) @comment
["=" ":" "[" "]" "${" "}"] @punctuation
(property (key) @key)
(substitution (key) @variable)
"#;

const NGINX: &str = r#"
(value) @string
((value) @variable (#match? @variable "^\\$"))
[(string_literal) (quoted_string_literal) (file) (mask) (location_route)] @string
[(numeric_literal) (time) (size) (cpumask)] @number
(boolean) @boolean
[(auto) (constant) (level) (connection_method) (var)] @variable
(comment) @comment
["{" "}" ";" "=" (location_modifier)] @punctuation
(attribute (keyword) @key)
(directive (keyword) @key)
["location" "if" "map"] @keyword
"#;

const SHELL: &str = r#"
["$" "&&" "||" "|" ">" ">>" "<" "&>" ";" ";;" "(" ")" "{" "}" "[" "]" "[[" "]]" "=" "$(" "${" "`"] @punctuation
[(string) (raw_string) (ansi_c_string) (heredoc_body) (heredoc_start) (heredoc_end)] @string
(number) @number
(file_descriptor) @number
(command_name) @function
(function_definition name: (word) @function)
((command argument: (word) @tag) (#match? @tag "^-"))
[(variable_name) (special_variable_name)] @variable
[(simple_expansion) (expansion)] @variable
(comment) @comment
["case" "do" "done" "elif" "else" "esac" "export" "fi" "for" "function" "if" "in" "local"
 "readonly" "declare" "select" "then" "unset" "until" "while"] @keyword
"#;

const PHP: &str = r#"
["(" ")" "[" "]" "{" "}" ";" "," "=>" "->" "::" "=" "."] @punctuation
[(string) (encapsed_string) (heredoc) (nowdoc)] @string
[(integer) (float)] @number
(boolean) @boolean
(null) @null
[(primitive_type) (cast_type)] @tag
(named_type) @tag
(class_declaration name: (name) @tag)
(variable_name) @variable
(function_definition name: (name) @function)
(method_declaration name: (name) @function)
(function_call_expression function: (_) @function)
(member_call_expression name: (name) @function)
(scoped_call_expression name: (name) @function)
(member_access_expression name: (name) @key)
(array_element_initializer . (_) @key . "=>")
["abstract" "and" "as" "break" "case" "catch" "class" "clone" "const" "continue" "declare"
 "default" "do" "echo" "else" "elseif" "enum" "exit" "extends" "final" "finally" "fn" "for"
 "foreach" "function" "global" "goto" "if" "implements" "include" "include_once" "instanceof"
 "insteadof" "interface" "match" "namespace" "new" "or" "print" "private" "protected" "public"
 "readonly" "require" "require_once" "return" "static" "switch" "throw" "trait" "try" "use"
 "while" "xor" "yield"] @keyword
[(php_tag) (php_end_tag)] @tag
(comment) @comment
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_decide_first() {
        assert_eq!(Language::detect("application.yaml", "{}"), Language::Yaml);
        assert_eq!(Language::detect("features.json", ""), Language::Json);
        assert_eq!(Language::detect(".dockerconfigjson", ""), Language::Json);
        assert_eq!(Language::detect("Cargo.toml", ""), Language::Toml);
        assert_eq!(Language::detect("php.ini", ""), Language::Ini);
        assert_eq!(Language::detect("app.properties", ""), Language::Properties);
        assert_eq!(Language::detect("entrypoint.sh", ""), Language::Shell);
        assert_eq!(Language::detect("nginx.conf", ""), Language::Nginx);
        assert_eq!(Language::detect(".htaccess", ""), Language::Apache);
        assert_eq!(Language::detect("htaccess", ""), Language::Apache);
        assert_eq!(Language::detect("httpd.conf", ""), Language::Apache);
        assert_eq!(Language::detect("wp-config.php", ""), Language::Php);
        assert_eq!(Language::detect("tls.crt", "a: b"), Language::PlainText);
        assert_eq!(Language::detect("password", "hunter2"), Language::PlainText);
    }

    #[test]
    fn contents_decide_otherwise() {
        let detect = |text: &str| Language::detect("config", text);
        assert_eq!(detect("#!/bin/sh\necho hi\n"), Language::Shell);
        assert_eq!(detect("#!/usr/bin/env bash\n"), Language::Shell);
        assert_eq!(
            detect("#!/usr/bin/env python3\nprint(1)\n"),
            Language::PlainText
        );
        assert_eq!(detect("set -e\nexec /app \"$@\"\n"), Language::Shell);
        assert_eq!(detect("  {\n  \"a\": 1\n}"), Language::Json);
        assert_eq!(detect("[1, 2]"), Language::Json);
        assert_eq!(
            detect("# server\n[server]\nport = 8080\nname = \"web\"\n[[workers]]\ncount = 2\n"),
            Language::Toml
        );
        assert_eq!(
            detect("[database]\nhost = db.example.com\nport = 5432\n"),
            Language::Ini
        );
        assert_eq!(
            detect(
                "server {\n    listen 80;\n    location / {\n        proxy_pass http://app;\n    }\n}\n"
            ),
            Language::Nginx
        );
        assert_eq!(
            detect("server:\n  port: 8080\nfeatures:\n  - a\n"),
            Language::Yaml
        );
        assert_eq!(
            detect("LOG_LEVEL=info\nexport PORT=8080\n"),
            Language::Shell
        );
        assert_eq!(
            detect("spring.datasource.url=jdbc:x\nserver.port=8080\n"),
            Language::Properties
        );
        assert_eq!(
            detect("-----BEGIN CERTIFICATE-----\nMIIB\n"),
            Language::PlainText
        );
        assert_eq!(detect("<?php\nreturn ['debug' => false];\n"), Language::Php);
        assert_eq!(
            detect(
                "# force https\nRewriteEngine On\nRewriteCond %{HTTPS} off\nRewriteRule ^ https://%{HTTP_HOST}%{REQUEST_URI} [L,R=301]\n"
            ),
            Language::Apache
        );
        assert_eq!(
            detect(
                "<IfModule mod_headers.c>\n  Header set X-Frame-Options \"DENY\"\n</IfModule>\n"
            ),
            Language::Apache
        );
        assert_eq!(detect("just some words"), Language::PlainText);
        assert_eq!(detect(""), Language::PlainText);
    }
}
