use rspc_procedure::State;

#[test]
fn state_get_mut_allows_in_place_mutation() {
    let mut state = State::default();
    state.insert(10u32);

    let val = state.get_mut::<u32>().expect("value should exist");
    *val += 5;

    assert_eq!(state.get::<u32>(), Some(&15u32));
    assert_eq!(state.remove::<u32>(), Some(15u32));
    assert_eq!(state.get_mut::<u32>(), None);
}
