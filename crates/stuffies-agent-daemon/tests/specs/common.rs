//! steps more than one capability names, defined once so the match is unambiguous.

use crate::world::Spec;

pub(crate) fn it_is_refused_as_invalid(world: &mut Spec) {
    assert_eq!(world.code(), -32602, "{:?}", world.response);
}

pub(crate) fn it_is_refused_as_missing(world: &mut Spec) {
    assert_eq!(world.code(), -32005, "{:?}", world.response);
}
