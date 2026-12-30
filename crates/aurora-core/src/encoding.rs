//! A leitura dos fontes do projeto, que nem sempre estão em UTF-8.
//!
//! Um arquivo salvo por um editor antigo no Windows vem em Windows-1252, e
//! um acento num comentário basta para ele não ser UTF-8. As ferramentas
//! leem bytes e o aceitam; a AURORA, que lê o texto para achar os módulos,
//! também precisa aceitar. Quem abre um fonte do usuário usa
//! [`read_source`], e não o `read_to_string`, que recusa o arquivo inteiro.
//! O arquivo nunca é regravado: a operação avisa ([`warnings`]) e segue.

use std::borrow::Cow;

use camino::{Utf8Path, Utf8PathBuf};

use crate::diagnostics::{Diagnostic, Severity};
use crate::process::windows_1252;
use crate::{Project, Tool};

/// O texto de um fonte: UTF-8 ou, nas linhas que não são, Windows-1252.
///
/// # Erros
///
/// Os de ler o arquivo, e `InvalidData` num UTF-16, que as ferramentas
/// também não leem: lido como Windows-1252, viraria um arquivo sem módulos.
pub(crate) fn read_source(path: &Utf8Path) -> std::io::Result<String> {
    let bytes = std::fs::read(path)?;
    if bytes.starts_with(&[0xFF, 0xFE]) || bytes.starts_with(&[0xFE, 0xFF]) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "the file is UTF-16, which the tools cannot read; save it as UTF-8",
        ));
    }
    Ok(match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(error) => decode(error.as_bytes()),
    })
}

/// `bytes` em texto, linha por linha: um arquivo editado em dois programas
/// pode ter as duas codificações, e cada linha fica com a sua.
pub(crate) fn decode(bytes: &[u8]) -> String {
    bytes
        .split_inclusive(|&b| b == b'\n')
        .map(|line| match std::str::from_utf8(line) {
            Ok(text) => Cow::Borrowed(text),
            Err(_) => Cow::Owned(line.iter().map(|&b| windows_1252(b)).collect()),
        })
        .collect()
}

/// A primeira linha de `path`, a partir de 1, que não é UTF-8; `None` num
/// arquivo todo em UTF-8 ou que não se lê.
fn first_foreign_line(path: &Utf8Path) -> Option<u32> {
    let bytes = std::fs::read(path).ok()?;
    let valid = std::str::from_utf8(&bytes).err()?.valid_up_to();
    let before = bytes[..valid].iter().filter(|&&b| b == b'\n').count();
    Some(u32::try_from(before).unwrap_or(u32::MAX).saturating_add(1))
}

/// O aviso de um arquivo que não está em UTF-8, com a primeira linha que o
/// mostra; `None` se ele está.
pub(crate) fn warning(path: &Utf8Path) -> Option<(String, u32)> {
    let line = first_foreign_line(path)?;
    Some((
        "The file is not UTF-8 and was read as Windows-1252. Save it as UTF-8 to remove this warning"
            .to_owned(),
        line,
    ))
}

/// Um aviso para cada um de `files` que não está em UTF-8, assinado por
/// `tool` (o GHDL, no VHDL). O que o build de um processador gerou fica de
/// fora, porque não é o usuário quem salva aquele arquivo, e um testbench
/// cocotb também, porque quem decide a codificação de um `.py` é o Python.
pub(crate) fn warnings<'a>(
    project: &Project,
    tool: Tool,
    files: impl IntoIterator<Item = &'a Utf8PathBuf>,
) -> Vec<Diagnostic> {
    let generated: Vec<&Utf8PathBuf> = project.processors().iter().map(|p| &p.output_dir).collect();
    let mut seen = std::collections::HashSet::new();
    files
        .into_iter()
        .filter(|file| {
            seen.insert(*file)
                && !crate::cocotb::is_testbench(file)
                && !generated.iter().any(|dir| file.starts_with(dir))
        })
        .filter_map(|file| {
            let (message, line) = warning(file)?;
            Some(Diagnostic {
                tool: if crate::hdl::is_vhdl(file) {
                    Tool::Ghdl
                } else {
                    tool
                },
                severity: Severity::Warning,
                message,
                file: Some(file.clone()),
                line: Some(line),
                column: None,
                raw: String::new(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(bytes: &[u8]) -> (tempfile::TempDir, Utf8PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = Utf8PathBuf::from_path_buf(dir.path().join("m.v")).unwrap();
        std::fs::write(&path, bytes).unwrap();
        (dir, path)
    }

    #[test]
    fn a_windows_1252_source_is_read_with_its_accents() {
        let (_dir, path) = file(b"// m\xF3dulo \x93x\x94\r\nmodule m;\r\nendmodule\r\n");
        assert_eq!(
            read_source(&path).unwrap(),
            "// módulo \u{201C}x\u{201D}\r\nmodule m;\r\nendmodule\r\n"
        );
        assert_eq!(warning(&path).unwrap().1, 1);
    }

    #[test]
    fn each_line_keeps_its_own_encoding() {
        let (_dir, path) = file(b"// \xC3\xA9\n// \xE9\n// caf\xE9");
        assert_eq!(read_source(&path).unwrap(), "// é\n// é\n// café");
        assert_eq!(warning(&path).unwrap().1, 2);
    }

    #[test]
    fn a_utf8_source_has_no_warning() {
        let (_dir, path) = file("// módulo\nmodule m; endmodule\n".as_bytes());
        assert_eq!(
            read_source(&path).unwrap(),
            "// módulo\nmodule m; endmodule\n"
        );
        assert_eq!(warning(&path), None);
    }

    #[test]
    fn a_utf16_source_is_refused() {
        let (_dir, path) = file(b"\xFF\xFEm\0o\0d\0");
        let error = read_source(&path).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("UTF-16"), "{error}");
    }
}
