use super::*;

#[test]
fn deleted_file_truncation_never_reports_the_previous_files_location() {
    let prefix = "diff --git a/old b/old\n--- a/old\n+++ a/old\n@@ -1 +1 @@\n-old\n+new\ndiff --git a/deleted b/deleted\n--- a/deleted\n+++ /dev/null\n@@ -1,100 +0,0 @@\n-line\n";
    assert_eq!(
        truncation_location(prefix),
        ("deleted", Some("@@ -1,100 +0,0 @@"))
    );
    let prefix = "diff --git a/old b/old\n@@ -1 +1 @@\ndiff --git a/next b/next\n";
    assert_eq!(truncation_location(prefix), ("a/next b/next", None));
}

#[test]
fn quoted_and_space_containing_paths_remain_identifiable() {
    assert_eq!(
        truncation_location("--- a/中文 name.ts\n+++ b/中文 name.ts\n"),
        ("中文 name.ts", None)
    );
    assert_eq!(
        truncation_location("--- \"a/tab\\tname.ts\"\n+++ \"b/tab\\tname.ts\"\n"),
        ("tab\\tname.ts", None)
    );
}
