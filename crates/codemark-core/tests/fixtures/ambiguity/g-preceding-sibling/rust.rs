#[cfg(unix)]
fn home_dir() -> String {
    String::from("/home")
}

#[cfg(windows)]
fn home_dir() -> String {
    String::from("C:\\Users")
}
