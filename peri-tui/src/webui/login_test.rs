use super::login::LoginState;

#[test]
fn test_login_创建后校验通过() {
    let state = LoginState::new();
    let sid = state.create_session();
    assert!(state.validate(&sid));
}

#[test]
fn test_login_未登录时校验失败() {
    let state = LoginState::new();
    assert!(!state.validate("any"));
}

#[test]
fn test_login_错误id校验失败() {
    let state = LoginState::new();
    let _ = state.create_session();
    assert!(!state.validate("wrong-id"));
}

#[test]
fn test_login_新登录使旧session失效() {
    let state = LoginState::new();
    let old = state.create_session();
    let new = state.create_session();
    assert!(!state.validate(&old));
    assert!(state.validate(&new));
}

#[test]
fn test_login_logout后校验失败() {
    let state = LoginState::new();
    let sid = state.create_session();
    state.logout();
    assert!(!state.validate(&sid));
}
