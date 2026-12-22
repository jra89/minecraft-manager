//! Minimal readers for the two Maven files the app needs: the version list
//! of an artifact and the dependencies of a pom. Both are machine-written
//! with a fixed shape, so this avoids a full XML parser.

/// The text of every `<tag>…</tag>` in `xml`.
fn elements<'a>(xml: &'a str, tag: &str) -> Vec<&'a str> {
    let close = format!("</{tag}>");
    xml.split(&format!("<{tag}>"))
        .skip(1)
        .filter_map(|rest| rest.split_once(&close))
        .map(|(text, _)| text.trim())
        .collect()
}

/// The `<version>` entries of a `maven-metadata.xml`.
pub fn versions(metadata: &str) -> Vec<String> {
    elements(metadata, "version")
        .into_iter()
        .map(str::to_string)
        .collect()
}

/// `(artifact, version)` of every dependency on `group` in a pom.
pub fn dependencies(pom: &str, group: &str) -> Vec<(String, String)> {
    elements(pom, "dependency")
        .into_iter()
        .filter_map(|dependency| {
            // The dependency's own fields come before any exclusions.
            let field = |tag| elements(dependency, tag).first().copied();
            (field("groupId")? == group)
                .then(|| Some((field("artifactId")?.into(), field("version")?.into())))?
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_versions() {
        let xml =
            "<latest>2</latest><versions><version>1</version>\n<version> 2 </version></versions>";
        assert_eq!(versions(xml), ["1", "2"]);
        assert!(versions("<version>cut off").is_empty());
    }

    #[test]
    fn reads_dependencies_of_one_group() {
        let pom = "<version>9</version><dependencies>\
            <dependency><groupId>org.x</groupId><artifactId>a</artifactId><version>1</version></dependency>\
            <dependency><groupId>com.y</groupId><artifactId>b</artifactId><version>2</version>\
            <exclusions><exclusion><groupId>*</groupId><artifactId>*</artifactId></exclusion></exclusions></dependency>\
            <dependency><groupId>com.y</groupId><artifactId>unversioned</artifactId></dependency>\
            </dependencies>";
        assert_eq!(dependencies(pom, "com.y"), [("b".into(), "2".into())]);
    }
}
