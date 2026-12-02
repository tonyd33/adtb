pub(crate) fn make() -> u8 {
    assert!(true);
    std::assert_eq!(crate::exported!(), textual!());
    nowhere!()
}
