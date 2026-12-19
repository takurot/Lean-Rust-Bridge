// @lean-bridge:managed DO NOT EDIT (schema_version=1, ir_digest=1e0e146817d85b24cbfc60d617f7327013295dc91a4029cdc5462e763c6853f5)
#![allow(warnings, clippy::all, clippy::pedantic)]

const __LB_TARGET_ID: &str = "AmrTask";
const __LB_IR_DIGEST: &str = "1e0e146817d85b24cbfc60d617f7327013295dc91a4029cdc5462e763c6853f5";
const __LB_BASE_OFFSET: &str = "";
const __LB_CASES_REL_PATH: &str = "lean-bridge/cases.jsonl";
const __LB_PROPTEST_CASES: ::std::primitive::u32 = 1000;
const __LB_MAX_REJECTS: ::std::primitive::u32 = 10000;
const __LB_MAX_SHRINK_ITERS: ::std::primitive::u32 = 1024;
const __LB_SEED: ::std::primitive::u64 = 42u64;
const __LB_VERIFICATION_MODE: &str = "random";
const __LB_EXHAUSTIVE_THRESHOLD: ::std::primitive::u64 = 100000u64;
const __LB_ORACLE_TIMEOUT_MS: ::std::primitive::u64 = 5000u64;
const __LB_TEST_TIMEOUT_MS: ::std::primitive::u64 = 120000u64;

type __LbModel_Phase = ::amr_task_fsm::task::Phase;
type __LbModel_State = ::amr_task_fsm::task::State;
type __LbModel_Event = ::amr_task_fsm::task::Event;
type __LbModel_Error = ::amr_task_fsm::task::Error;
type __LbState = __LbModel_State;
type __LbEvent = __LbModel_Event;
type __LbError = __LbModel_Error;
use ::amr_task_fsm::task::step as __lb_transition;

fn __lb_assert_clone_debug<T: ::std::clone::Clone + ::std::fmt::Debug>() {}

const _: fn() = || {
    __lb_assert_clone_debug::<__LbModel_Phase>();
    __lb_assert_clone_debug::<__LbModel_State>();
    __lb_assert_clone_debug::<__LbModel_Event>();
    __lb_assert_clone_debug::<__LbModel_Error>();
    let _: fn(__LbState, __LbEvent) -> ::std::result::Result<__LbState, __LbError> = __lb_transition;
};

enum __LbWire_Phase {
    __LbV0,
    __LbV1,
    __LbV2,
    __LbV3,
    __LbV4,
    __LbV5,
    __LbV6,
}
impl __LbWire_Phase {
    fn tag_name(&self) -> &'static str {
        match self {
            Self::__LbV0 => "Idle",
            Self::__LbV1 => "Assigned",
            Self::__LbV2 => "Executing",
            Self::__LbV3 => "Paused",
            Self::__LbV4 => "Completed",
            Self::__LbV5 => "Failed",
            Self::__LbV6 => "Cancelled",
        }
    }
}
impl ::serde::Serialize for __LbWire_Phase {
    fn serialize<S: ::serde::Serializer>(&self, __lb_ser: S) -> ::std::result::Result<S::Ok, S::Error> {
        match self {
            Self::__LbV0 => ::serde::Serialize::serialize(&::lean_bridge_runtime::protocol::WireUnitEnum { tag: "Idle".to_owned() }, __lb_ser),
            Self::__LbV1 => ::serde::Serialize::serialize(&::lean_bridge_runtime::protocol::WireUnitEnum { tag: "Assigned".to_owned() }, __lb_ser),
            Self::__LbV2 => ::serde::Serialize::serialize(&::lean_bridge_runtime::protocol::WireUnitEnum { tag: "Executing".to_owned() }, __lb_ser),
            Self::__LbV3 => ::serde::Serialize::serialize(&::lean_bridge_runtime::protocol::WireUnitEnum { tag: "Paused".to_owned() }, __lb_ser),
            Self::__LbV4 => ::serde::Serialize::serialize(&::lean_bridge_runtime::protocol::WireUnitEnum { tag: "Completed".to_owned() }, __lb_ser),
            Self::__LbV5 => ::serde::Serialize::serialize(&::lean_bridge_runtime::protocol::WireUnitEnum { tag: "Failed".to_owned() }, __lb_ser),
            Self::__LbV6 => ::serde::Serialize::serialize(&::lean_bridge_runtime::protocol::WireUnitEnum { tag: "Cancelled".to_owned() }, __lb_ser),
        }
    }
}
impl<'de> ::serde::Deserialize<'de> for __LbWire_Phase {
    fn deserialize<D: ::serde::Deserializer<'de>>(__lb_de: D) -> ::std::result::Result<Self, D::Error> {
        let __lb_w = <::lean_bridge_runtime::protocol::WireEnum as ::serde::Deserialize>::deserialize(__lb_de)?;
        match __lb_w.tag.as_str() {
            "Idle" => {
                __lb_w.expect_unit().map_err(::serde::de::Error::custom)?;
                ::std::result::Result::Ok(Self::__LbV0)
            }
            "Assigned" => {
                __lb_w.expect_unit().map_err(::serde::de::Error::custom)?;
                ::std::result::Result::Ok(Self::__LbV1)
            }
            "Executing" => {
                __lb_w.expect_unit().map_err(::serde::de::Error::custom)?;
                ::std::result::Result::Ok(Self::__LbV2)
            }
            "Paused" => {
                __lb_w.expect_unit().map_err(::serde::de::Error::custom)?;
                ::std::result::Result::Ok(Self::__LbV3)
            }
            "Completed" => {
                __lb_w.expect_unit().map_err(::serde::de::Error::custom)?;
                ::std::result::Result::Ok(Self::__LbV4)
            }
            "Failed" => {
                __lb_w.expect_unit().map_err(::serde::de::Error::custom)?;
                ::std::result::Result::Ok(Self::__LbV5)
            }
            "Cancelled" => {
                __lb_w.expect_unit().map_err(::serde::de::Error::custom)?;
                ::std::result::Result::Ok(Self::__LbV6)
            }
            __lb_other => ::std::result::Result::Err(::serde::de::Error::custom(::std::format!("unknown enum variant '{}' for Phase", __lb_other))),
        }
    }
}
impl ::lean_bridge_runtime::value::ToCanonicalValue for __LbWire_Phase {
    fn to_canonical_value(&self) -> ::lean_bridge_runtime::value::CanonicalValue {
        match self {
            Self::__LbV0 => ::lean_bridge_runtime::value::CanonicalValue::Enum { tag: "Idle".to_owned(), value: ::std::option::Option::None },
            Self::__LbV1 => ::lean_bridge_runtime::value::CanonicalValue::Enum { tag: "Assigned".to_owned(), value: ::std::option::Option::None },
            Self::__LbV2 => ::lean_bridge_runtime::value::CanonicalValue::Enum { tag: "Executing".to_owned(), value: ::std::option::Option::None },
            Self::__LbV3 => ::lean_bridge_runtime::value::CanonicalValue::Enum { tag: "Paused".to_owned(), value: ::std::option::Option::None },
            Self::__LbV4 => ::lean_bridge_runtime::value::CanonicalValue::Enum { tag: "Completed".to_owned(), value: ::std::option::Option::None },
            Self::__LbV5 => ::lean_bridge_runtime::value::CanonicalValue::Enum { tag: "Failed".to_owned(), value: ::std::option::Option::None },
            Self::__LbV6 => ::lean_bridge_runtime::value::CanonicalValue::Enum { tag: "Cancelled".to_owned(), value: ::std::option::Option::None },
        }
    }
}
fn __lb_encode_Phase(__lb_v: &::amr_task_fsm::task::Phase) -> __LbWire_Phase {
    match __lb_v {
        ::amr_task_fsm::task::Phase::Idle => __LbWire_Phase::__LbV0,
        ::amr_task_fsm::task::Phase::Assigned => __LbWire_Phase::__LbV1,
        ::amr_task_fsm::task::Phase::Executing => __LbWire_Phase::__LbV2,
        ::amr_task_fsm::task::Phase::Paused => __LbWire_Phase::__LbV3,
        ::amr_task_fsm::task::Phase::Completed => __LbWire_Phase::__LbV4,
        ::amr_task_fsm::task::Phase::Failed => __LbWire_Phase::__LbV5,
        ::amr_task_fsm::task::Phase::Cancelled => __LbWire_Phase::__LbV6,
    }
}
fn __lb_decode_Phase(__lb_w: &__LbWire_Phase) -> ::std::result::Result<::amr_task_fsm::task::Phase, ::std::string::String> {
    match __lb_w {
        __LbWire_Phase::__LbV0 => ::std::result::Result::Ok(::amr_task_fsm::task::Phase::Idle),
        __LbWire_Phase::__LbV1 => ::std::result::Result::Ok(::amr_task_fsm::task::Phase::Assigned),
        __LbWire_Phase::__LbV2 => ::std::result::Result::Ok(::amr_task_fsm::task::Phase::Executing),
        __LbWire_Phase::__LbV3 => ::std::result::Result::Ok(::amr_task_fsm::task::Phase::Paused),
        __LbWire_Phase::__LbV4 => ::std::result::Result::Ok(::amr_task_fsm::task::Phase::Completed),
        __LbWire_Phase::__LbV5 => ::std::result::Result::Ok(::amr_task_fsm::task::Phase::Failed),
        __LbWire_Phase::__LbV6 => ::std::result::Result::Ok(::amr_task_fsm::task::Phase::Cancelled),
    }
}

#[derive(::serde::Serialize, ::serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct __LbWire_State {
    phase: __LbWire_Phase,
    #[serde(with = "::lean_bridge_runtime::strict_json::u8_str")]
    priority: ::std::primitive::u8,
}
impl ::lean_bridge_runtime::value::ToCanonicalValue for __LbWire_State {
    fn to_canonical_value(&self) -> ::lean_bridge_runtime::value::CanonicalValue {
        let mut __lb_fields = ::std::collections::BTreeMap::new();
        __lb_fields.insert("phase".to_owned(), ::lean_bridge_runtime::value::ToCanonicalValue::to_canonical_value(&self.phase));
        __lb_fields.insert("priority".to_owned(), ::lean_bridge_runtime::value::ToCanonicalValue::to_canonical_value(&self.priority));
        ::lean_bridge_runtime::value::CanonicalValue::Struct(__lb_fields)
    }
}
fn __lb_encode_State(__lb_v: &::amr_task_fsm::task::State) -> __LbWire_State {
    __LbWire_State {
        phase: __lb_encode_Phase(&__lb_v.phase),
        priority: __lb_v.priority,
    }
}
fn __lb_decode_State(__lb_w: &__LbWire_State) -> ::std::result::Result<::amr_task_fsm::task::State, ::std::string::String> {
    ::std::result::Result::Ok(::amr_task_fsm::task::State {
        phase: __lb_decode_Phase(&__lb_w.phase)?,
        priority: __lb_w.priority,
    })
}

enum __LbWire_Event {
    __LbV0,
    __LbV1,
    __LbV2,
    __LbV3,
    __LbV4,
    __LbV5,
    __LbV6,
}
impl __LbWire_Event {
    fn tag_name(&self) -> &'static str {
        match self {
            Self::__LbV0 => "Assign",
            Self::__LbV1 => "Start",
            Self::__LbV2 => "Pause",
            Self::__LbV3 => "Resume",
            Self::__LbV4 => "Complete",
            Self::__LbV5 => "Fail",
            Self::__LbV6 => "Cancel",
        }
    }
}
impl ::serde::Serialize for __LbWire_Event {
    fn serialize<S: ::serde::Serializer>(&self, __lb_ser: S) -> ::std::result::Result<S::Ok, S::Error> {
        match self {
            Self::__LbV0 => ::serde::Serialize::serialize(&::lean_bridge_runtime::protocol::WireUnitEnum { tag: "Assign".to_owned() }, __lb_ser),
            Self::__LbV1 => ::serde::Serialize::serialize(&::lean_bridge_runtime::protocol::WireUnitEnum { tag: "Start".to_owned() }, __lb_ser),
            Self::__LbV2 => ::serde::Serialize::serialize(&::lean_bridge_runtime::protocol::WireUnitEnum { tag: "Pause".to_owned() }, __lb_ser),
            Self::__LbV3 => ::serde::Serialize::serialize(&::lean_bridge_runtime::protocol::WireUnitEnum { tag: "Resume".to_owned() }, __lb_ser),
            Self::__LbV4 => ::serde::Serialize::serialize(&::lean_bridge_runtime::protocol::WireUnitEnum { tag: "Complete".to_owned() }, __lb_ser),
            Self::__LbV5 => ::serde::Serialize::serialize(&::lean_bridge_runtime::protocol::WireUnitEnum { tag: "Fail".to_owned() }, __lb_ser),
            Self::__LbV6 => ::serde::Serialize::serialize(&::lean_bridge_runtime::protocol::WireUnitEnum { tag: "Cancel".to_owned() }, __lb_ser),
        }
    }
}
impl<'de> ::serde::Deserialize<'de> for __LbWire_Event {
    fn deserialize<D: ::serde::Deserializer<'de>>(__lb_de: D) -> ::std::result::Result<Self, D::Error> {
        let __lb_w = <::lean_bridge_runtime::protocol::WireEnum as ::serde::Deserialize>::deserialize(__lb_de)?;
        match __lb_w.tag.as_str() {
            "Assign" => {
                __lb_w.expect_unit().map_err(::serde::de::Error::custom)?;
                ::std::result::Result::Ok(Self::__LbV0)
            }
            "Start" => {
                __lb_w.expect_unit().map_err(::serde::de::Error::custom)?;
                ::std::result::Result::Ok(Self::__LbV1)
            }
            "Pause" => {
                __lb_w.expect_unit().map_err(::serde::de::Error::custom)?;
                ::std::result::Result::Ok(Self::__LbV2)
            }
            "Resume" => {
                __lb_w.expect_unit().map_err(::serde::de::Error::custom)?;
                ::std::result::Result::Ok(Self::__LbV3)
            }
            "Complete" => {
                __lb_w.expect_unit().map_err(::serde::de::Error::custom)?;
                ::std::result::Result::Ok(Self::__LbV4)
            }
            "Fail" => {
                __lb_w.expect_unit().map_err(::serde::de::Error::custom)?;
                ::std::result::Result::Ok(Self::__LbV5)
            }
            "Cancel" => {
                __lb_w.expect_unit().map_err(::serde::de::Error::custom)?;
                ::std::result::Result::Ok(Self::__LbV6)
            }
            __lb_other => ::std::result::Result::Err(::serde::de::Error::custom(::std::format!("unknown enum variant '{}' for Event", __lb_other))),
        }
    }
}
impl ::lean_bridge_runtime::value::ToCanonicalValue for __LbWire_Event {
    fn to_canonical_value(&self) -> ::lean_bridge_runtime::value::CanonicalValue {
        match self {
            Self::__LbV0 => ::lean_bridge_runtime::value::CanonicalValue::Enum { tag: "Assign".to_owned(), value: ::std::option::Option::None },
            Self::__LbV1 => ::lean_bridge_runtime::value::CanonicalValue::Enum { tag: "Start".to_owned(), value: ::std::option::Option::None },
            Self::__LbV2 => ::lean_bridge_runtime::value::CanonicalValue::Enum { tag: "Pause".to_owned(), value: ::std::option::Option::None },
            Self::__LbV3 => ::lean_bridge_runtime::value::CanonicalValue::Enum { tag: "Resume".to_owned(), value: ::std::option::Option::None },
            Self::__LbV4 => ::lean_bridge_runtime::value::CanonicalValue::Enum { tag: "Complete".to_owned(), value: ::std::option::Option::None },
            Self::__LbV5 => ::lean_bridge_runtime::value::CanonicalValue::Enum { tag: "Fail".to_owned(), value: ::std::option::Option::None },
            Self::__LbV6 => ::lean_bridge_runtime::value::CanonicalValue::Enum { tag: "Cancel".to_owned(), value: ::std::option::Option::None },
        }
    }
}
fn __lb_encode_Event(__lb_v: &::amr_task_fsm::task::Event) -> __LbWire_Event {
    match __lb_v {
        ::amr_task_fsm::task::Event::Assign => __LbWire_Event::__LbV0,
        ::amr_task_fsm::task::Event::Start => __LbWire_Event::__LbV1,
        ::amr_task_fsm::task::Event::Pause => __LbWire_Event::__LbV2,
        ::amr_task_fsm::task::Event::Resume => __LbWire_Event::__LbV3,
        ::amr_task_fsm::task::Event::Complete => __LbWire_Event::__LbV4,
        ::amr_task_fsm::task::Event::Fail => __LbWire_Event::__LbV5,
        ::amr_task_fsm::task::Event::Cancel => __LbWire_Event::__LbV6,
    }
}
fn __lb_decode_Event(__lb_w: &__LbWire_Event) -> ::std::result::Result<::amr_task_fsm::task::Event, ::std::string::String> {
    match __lb_w {
        __LbWire_Event::__LbV0 => ::std::result::Result::Ok(::amr_task_fsm::task::Event::Assign),
        __LbWire_Event::__LbV1 => ::std::result::Result::Ok(::amr_task_fsm::task::Event::Start),
        __LbWire_Event::__LbV2 => ::std::result::Result::Ok(::amr_task_fsm::task::Event::Pause),
        __LbWire_Event::__LbV3 => ::std::result::Result::Ok(::amr_task_fsm::task::Event::Resume),
        __LbWire_Event::__LbV4 => ::std::result::Result::Ok(::amr_task_fsm::task::Event::Complete),
        __LbWire_Event::__LbV5 => ::std::result::Result::Ok(::amr_task_fsm::task::Event::Fail),
        __LbWire_Event::__LbV6 => ::std::result::Result::Ok(::amr_task_fsm::task::Event::Cancel),
    }
}

enum __LbWire_Error {
    __LbV0,
    __LbV1,
    __LbV2,
}
impl __LbWire_Error {
    fn tag_name(&self) -> &'static str {
        match self {
            Self::__LbV0 => "AlreadyActive",
            Self::__LbV1 => "TerminalTask",
            Self::__LbV2 => "InvalidTransition",
        }
    }
}
impl ::serde::Serialize for __LbWire_Error {
    fn serialize<S: ::serde::Serializer>(&self, __lb_ser: S) -> ::std::result::Result<S::Ok, S::Error> {
        match self {
            Self::__LbV0 => ::serde::Serialize::serialize(&::lean_bridge_runtime::protocol::WireUnitEnum { tag: "AlreadyActive".to_owned() }, __lb_ser),
            Self::__LbV1 => ::serde::Serialize::serialize(&::lean_bridge_runtime::protocol::WireUnitEnum { tag: "TerminalTask".to_owned() }, __lb_ser),
            Self::__LbV2 => ::serde::Serialize::serialize(&::lean_bridge_runtime::protocol::WireUnitEnum { tag: "InvalidTransition".to_owned() }, __lb_ser),
        }
    }
}
impl<'de> ::serde::Deserialize<'de> for __LbWire_Error {
    fn deserialize<D: ::serde::Deserializer<'de>>(__lb_de: D) -> ::std::result::Result<Self, D::Error> {
        let __lb_w = <::lean_bridge_runtime::protocol::WireEnum as ::serde::Deserialize>::deserialize(__lb_de)?;
        match __lb_w.tag.as_str() {
            "AlreadyActive" => {
                __lb_w.expect_unit().map_err(::serde::de::Error::custom)?;
                ::std::result::Result::Ok(Self::__LbV0)
            }
            "TerminalTask" => {
                __lb_w.expect_unit().map_err(::serde::de::Error::custom)?;
                ::std::result::Result::Ok(Self::__LbV1)
            }
            "InvalidTransition" => {
                __lb_w.expect_unit().map_err(::serde::de::Error::custom)?;
                ::std::result::Result::Ok(Self::__LbV2)
            }
            __lb_other => ::std::result::Result::Err(::serde::de::Error::custom(::std::format!("unknown enum variant '{}' for Error", __lb_other))),
        }
    }
}
impl ::lean_bridge_runtime::value::ToCanonicalValue for __LbWire_Error {
    fn to_canonical_value(&self) -> ::lean_bridge_runtime::value::CanonicalValue {
        match self {
            Self::__LbV0 => ::lean_bridge_runtime::value::CanonicalValue::Enum { tag: "AlreadyActive".to_owned(), value: ::std::option::Option::None },
            Self::__LbV1 => ::lean_bridge_runtime::value::CanonicalValue::Enum { tag: "TerminalTask".to_owned(), value: ::std::option::Option::None },
            Self::__LbV2 => ::lean_bridge_runtime::value::CanonicalValue::Enum { tag: "InvalidTransition".to_owned(), value: ::std::option::Option::None },
        }
    }
}
fn __lb_encode_Error(__lb_v: &::amr_task_fsm::task::Error) -> __LbWire_Error {
    match __lb_v {
        ::amr_task_fsm::task::Error::AlreadyActive => __LbWire_Error::__LbV0,
        ::amr_task_fsm::task::Error::TerminalTask => __LbWire_Error::__LbV1,
        ::amr_task_fsm::task::Error::InvalidTransition => __LbWire_Error::__LbV2,
    }
}
fn __lb_decode_Error(__lb_w: &__LbWire_Error) -> ::std::result::Result<::amr_task_fsm::task::Error, ::std::string::String> {
    match __lb_w {
        __LbWire_Error::__LbV0 => ::std::result::Result::Ok(::amr_task_fsm::task::Error::AlreadyActive),
        __LbWire_Error::__LbV1 => ::std::result::Result::Ok(::amr_task_fsm::task::Error::TerminalTask),
        __LbWire_Error::__LbV2 => ::std::result::Result::Ok(::amr_task_fsm::task::Error::InvalidTransition),
    }
}

struct __LbCodec;
impl ::lean_bridge_runtime::harness::BridgeCodec for __LbCodec {
    type State = __LbState;
    type Event = __LbEvent;
    type Output = ::std::result::Result<__LbState, __LbError>;
    type WireState = __LbWire_State;
    type WireEvent = __LbWire_Event;
    type WireResult = ::lean_bridge_runtime::protocol::WireResult<__LbWire_State, __LbWire_Error>;
    fn encode_state(&self, state: &Self::State) -> Self::WireState { __lb_encode_State(state) }
    fn decode_state(&self, wire: &Self::WireState) -> ::std::result::Result<Self::State, ::std::string::String> { __lb_decode_State(wire) }
    fn encode_event(&self, event: &Self::Event) -> Self::WireEvent { __lb_encode_Event(event) }
    fn decode_event(&self, wire: &Self::WireEvent) -> ::std::result::Result<Self::Event, ::std::string::String> { __lb_decode_Event(wire) }
    fn encode_output(&self, output: &Self::Output) -> Self::WireResult {
        match output {
            ::std::result::Result::Ok(s) => ::lean_bridge_runtime::protocol::WireResult::Ok(self.encode_state(s)),
            ::std::result::Result::Err(e) => ::lean_bridge_runtime::protocol::WireResult::Err(__lb_encode_Error(e)),
        }
    }
    fn event_tag<'a>(&self, wire: &'a Self::WireEvent) -> &'a str { wire.tag_name() }
}

fn __lb_strategy_Phase() -> ::proptest::strategy::BoxedStrategy<__LbModel_Phase> {
    let __lb_variants: ::std::vec::Vec<::proptest::strategy::BoxedStrategy<__LbModel_Phase>> = ::std::vec![
        ::proptest::strategy::Strategy::boxed(::proptest::strategy::Just(__LbModel_Phase::Idle)),
        ::proptest::strategy::Strategy::boxed(::proptest::strategy::Just(__LbModel_Phase::Assigned)),
        ::proptest::strategy::Strategy::boxed(::proptest::strategy::Just(__LbModel_Phase::Executing)),
        ::proptest::strategy::Strategy::boxed(::proptest::strategy::Just(__LbModel_Phase::Paused)),
        ::proptest::strategy::Strategy::boxed(::proptest::strategy::Just(__LbModel_Phase::Completed)),
        ::proptest::strategy::Strategy::boxed(::proptest::strategy::Just(__LbModel_Phase::Failed)),
        ::proptest::strategy::Strategy::boxed(::proptest::strategy::Just(__LbModel_Phase::Cancelled)),
    ];
    ::proptest::strategy::Strategy::boxed(::proptest::strategy::Union::new(__lb_variants))
}

fn __lb_strategy_State() -> ::proptest::strategy::BoxedStrategy<__LbModel_State> {
    ::proptest::strategy::Strategy::boxed(::proptest::strategy::Strategy::prop_map(
        (__lb_strategy_Phase(), ::proptest::strategy::Strategy::boxed(::proptest::strategy::Union::new_weighted(::std::vec![(3u32, ::proptest::strategy::Strategy::boxed(0u8..=9u8)), (1u32, ::proptest::strategy::Strategy::boxed(::proptest::sample::select(::std::vec![0u8, 1u8, 8u8, 9u8])))]))),
        |(__lb_f0, __lb_f1)| __LbModel_State { phase: __lb_f0, priority: __lb_f1 }
    ))
}

fn __lb_strategy_Event() -> ::proptest::strategy::BoxedStrategy<__LbModel_Event> {
    let __lb_variants: ::std::vec::Vec<::proptest::strategy::BoxedStrategy<__LbModel_Event>> = ::std::vec![
        ::proptest::strategy::Strategy::boxed(::proptest::strategy::Just(__LbModel_Event::Assign)),
        ::proptest::strategy::Strategy::boxed(::proptest::strategy::Just(__LbModel_Event::Start)),
        ::proptest::strategy::Strategy::boxed(::proptest::strategy::Just(__LbModel_Event::Pause)),
        ::proptest::strategy::Strategy::boxed(::proptest::strategy::Just(__LbModel_Event::Resume)),
        ::proptest::strategy::Strategy::boxed(::proptest::strategy::Just(__LbModel_Event::Complete)),
        ::proptest::strategy::Strategy::boxed(::proptest::strategy::Just(__LbModel_Event::Fail)),
        ::proptest::strategy::Strategy::boxed(::proptest::strategy::Just(__LbModel_Event::Cancel)),
    ];
    ::proptest::strategy::Strategy::boxed(::proptest::strategy::Union::new(__lb_variants))
}

fn __lb_strategy_Error() -> ::proptest::strategy::BoxedStrategy<__LbModel_Error> {
    let __lb_variants: ::std::vec::Vec<::proptest::strategy::BoxedStrategy<__LbModel_Error>> = ::std::vec![
        ::proptest::strategy::Strategy::boxed(::proptest::strategy::Just(__LbModel_Error::AlreadyActive)),
        ::proptest::strategy::Strategy::boxed(::proptest::strategy::Just(__LbModel_Error::TerminalTask)),
        ::proptest::strategy::Strategy::boxed(::proptest::strategy::Just(__LbModel_Error::InvalidTransition)),
    ];
    ::proptest::strategy::Strategy::boxed(::proptest::strategy::Union::new(__lb_variants))
}

fn state_strategy() -> ::proptest::strategy::BoxedStrategy<__LbState> {
    __lb_strategy_State()
}

fn event_strategy() -> ::proptest::strategy::BoxedStrategy<__LbEvent> {
    __lb_strategy_Event()
}

fn __lb_enum_Phase() -> ::std::boxed::Box<dyn ::std::iter::Iterator<Item = __LbModel_Phase>> {
    ::std::boxed::Box::new((0usize..7).flat_map(|__lb_idx| -> ::std::boxed::Box<dyn ::std::iter::Iterator<Item = __LbModel_Phase>> {
        match __lb_idx {
            0 => ::std::boxed::Box::new(::std::iter::once(__LbModel_Phase::Idle)),
            1 => ::std::boxed::Box::new(::std::iter::once(__LbModel_Phase::Assigned)),
            2 => ::std::boxed::Box::new(::std::iter::once(__LbModel_Phase::Executing)),
            3 => ::std::boxed::Box::new(::std::iter::once(__LbModel_Phase::Paused)),
            4 => ::std::boxed::Box::new(::std::iter::once(__LbModel_Phase::Completed)),
            5 => ::std::boxed::Box::new(::std::iter::once(__LbModel_Phase::Failed)),
            6 => ::std::boxed::Box::new(::std::iter::once(__LbModel_Phase::Cancelled)),
            _ => ::std::unreachable!(),
        }
    }))
}

fn __lb_enum_State() -> ::std::boxed::Box<dyn ::std::iter::Iterator<Item = __LbModel_State>> {
    ::std::boxed::Box::new({__lb_enum_Phase().flat_map(move |__lb_f0| ::std::boxed::Box::new({let __lb_f0 = ::std::clone::Clone::clone(&__lb_f0); ::std::boxed::Box::new(0u8..=9u8).map(move |__lb_f1| __LbModel_State { phase: ::std::clone::Clone::clone(&__lb_f0), priority: __lb_f1 })}) as ::std::boxed::Box<dyn ::std::iter::Iterator<Item = __LbModel_State>>)}) as ::std::boxed::Box<dyn ::std::iter::Iterator<Item = __LbModel_State>>
}

fn __lb_enum_Event() -> ::std::boxed::Box<dyn ::std::iter::Iterator<Item = __LbModel_Event>> {
    ::std::boxed::Box::new((0usize..7).flat_map(|__lb_idx| -> ::std::boxed::Box<dyn ::std::iter::Iterator<Item = __LbModel_Event>> {
        match __lb_idx {
            0 => ::std::boxed::Box::new(::std::iter::once(__LbModel_Event::Assign)),
            1 => ::std::boxed::Box::new(::std::iter::once(__LbModel_Event::Start)),
            2 => ::std::boxed::Box::new(::std::iter::once(__LbModel_Event::Pause)),
            3 => ::std::boxed::Box::new(::std::iter::once(__LbModel_Event::Resume)),
            4 => ::std::boxed::Box::new(::std::iter::once(__LbModel_Event::Complete)),
            5 => ::std::boxed::Box::new(::std::iter::once(__LbModel_Event::Fail)),
            6 => ::std::boxed::Box::new(::std::iter::once(__LbModel_Event::Cancel)),
            _ => ::std::unreachable!(),
        }
    }))
}

fn __lb_coverage_spec(
    requested_mode: ::lean_bridge_runtime::coverage::VerificationMode,
    exhaustive_threshold: ::std::primitive::u64,
) -> ::lean_bridge_runtime::coverage::CoverageSpec {
    let mut configured_ranges = ::std::collections::BTreeMap::new();
    configured_ranges.insert("State.priority".to_owned(), (0u64, 9u64));
    ::lean_bridge_runtime::coverage::CoverageSpec {
        requested_mode,
        exhaustive_threshold,
        event_tags: ::std::vec!["Assign".to_owned(), "Start".to_owned(), "Pause".to_owned(), "Resume".to_owned(), "Complete".to_owned(), "Fail".to_owned(), "Cancel".to_owned()],
        error_tags: ::std::vec!["AlreadyActive".to_owned(), "TerminalTask".to_owned(), "InvalidTransition".to_owned()],
        error_struct_name: ::std::option::Option::None,
        state_type_name: "State".to_owned(),
        state_schema: ::std::option::Option::Some(::lean_bridge_runtime::coverage::DomainSchema::Struct { fields: ::std::vec![("phase".to_owned(), ::lean_bridge_runtime::coverage::DomainSchema::Enum { variants: ::std::vec![("Idle".to_owned(), ::std::option::Option::None), ("Assigned".to_owned(), ::std::option::Option::None), ("Executing".to_owned(), ::std::option::Option::None), ("Paused".to_owned(), ::std::option::Option::None), ("Completed".to_owned(), ::std::option::Option::None), ("Failed".to_owned(), ::std::option::Option::None), ("Cancelled".to_owned(), ::std::option::Option::None)] }), ("priority".to_owned(), ::lean_bridge_runtime::coverage::DomainSchema::Uint { min: 0u64, max: 9u64, boundaries: ::std::vec![0u64, 1u64, 8u64, 9u64] })] }),
        event_schema: ::std::option::Option::Some(::lean_bridge_runtime::coverage::DomainSchema::Enum { variants: ::std::vec![("Assign".to_owned(), ::std::option::Option::None), ("Start".to_owned(), ::std::option::Option::None), ("Pause".to_owned(), ::std::option::Option::None), ("Resume".to_owned(), ::std::option::Option::None), ("Complete".to_owned(), ::std::option::Option::None), ("Fail".to_owned(), ::std::option::Option::None), ("Cancel".to_owned(), ::std::option::Option::None)] }),
        configured_state_space: ::std::option::Option::Some(70u128),
        configured_event_space: ::std::option::Option::Some(7u128),
        configured_input_space: ::std::option::Option::Some(490u128),
        configured_ranges,
        unbounded_fields: ::std::vec![],
    }
}


fn __lb_opt_env_utf8(name: &str) -> ::std::option::Option<::std::string::String> {
    match ::std::env::var(name) {
        ::std::result::Result::Ok(raw) => ::std::option::Option::Some(raw),
        ::std::result::Result::Err(::std::env::VarError::NotPresent) => ::std::option::Option::None,
        ::std::result::Result::Err(::std::env::VarError::NotUnicode(_)) => {
            panic!("[lean-bridge exit=4] non-UTF-8 environment variable for {name}");
        }
    }
}

fn __lb_opt_env_path(name: &str) -> ::std::option::Option<::std::path::PathBuf> {
    let raw = ::std::env::var_os(name)?;
    if raw.is_empty() {
        panic!("[lean-bridge exit=4] empty path override for {name} is not allowed");
    }
    ::std::option::Option::Some(::std::path::PathBuf::from(raw))
}

fn __lb_parse_opt_u32(name: &str) -> ::std::option::Option<::std::primitive::u32> {
    let raw = __lb_opt_env_utf8(name)?;
    match ::lean_bridge_runtime::strict_json::parse_u32_str(&raw) {
        ::std::result::Result::Ok(v) => ::std::option::Option::Some(v),
        ::std::result::Result::Err(err) => {
            panic!("[lean-bridge exit=4] invalid {name}='{raw}': {err}");
        }
    }
}

fn __lb_parse_opt_pos_u64(name: &str) -> ::std::option::Option<::std::primitive::u64> {
    let raw = __lb_opt_env_utf8(name)?;
    match ::lean_bridge_runtime::strict_json::parse_u64_str(&raw) {
        ::std::result::Result::Ok(v) if v > 0 => ::std::option::Option::Some(v),
        ::std::result::Result::Ok(_) => {
            panic!("[lean-bridge exit=4] invalid {name}='0': must be > 0");
        }
        ::std::result::Result::Err(err) => {
            panic!("[lean-bridge exit=4] invalid {name}='{raw}': {err}");
        }
    }
}

fn __lb_parse_opt_u64(name: &str) -> ::std::option::Option<::std::primitive::u64> {
    let raw = __lb_opt_env_utf8(name)?;
    match ::lean_bridge_runtime::strict_json::parse_u64_str(&raw) {
        ::std::result::Result::Ok(v) => ::std::option::Option::Some(v),
        ::std::result::Result::Err(err) => {
            panic!("[lean-bridge exit=4] invalid {name}='{raw}': {err}");
        }
    }
}

fn __lb_write_exit6_completion(
    artifact_dir: &::std::path::Path,
    run_id: &str,
    seed: ::std::primitive::u64,
    base: ::std::option::Option<&::lean_bridge_runtime::record::CompletionRecord>,
) {
    let record = match base {
        ::std::option::Option::Some(prev) => ::lean_bridge_runtime::record::CompletionRecord {
            schema_version: prev.schema_version,
            target_id: prev.target_id.clone(),
            run_id: prev.run_id.clone(),
            ir_digest: prev.ir_digest.clone(),
            exit_code: ::lean_bridge_runtime::oracle::ExitCode::RuntimeOrIpcError.as_i32(),
            passed: false,
            fixture_cases_executed: prev.fixture_cases_executed,
            random_valid_cases_executed: prev.random_valid_cases_executed,
            random_rejected_cases: prev.random_rejected_cases,
            exhaustive_valid_cases_executed: prev.exhaustive_valid_cases_executed,
            exhaustive_rejected_cases: prev.exhaustive_rejected_cases,
            event_counts: prev.event_counts.clone(),
            result_counts: prev.result_counts.clone(),
            duration_ms: prev.duration_ms,
            seed: prev.seed,
            rng_algorithm: prev.rng_algorithm.clone(),
            failure_code: ::std::option::Option::None,
            case_file: ::std::option::Option::None,
            coverage: ::std::option::Option::None,
        },
        ::std::option::Option::None => ::lean_bridge_runtime::record::CompletionRecord {
            schema_version: ::lean_bridge_runtime::record::RECORD_SCHEMA_VERSION,
            target_id: __LB_TARGET_ID.to_owned(),
            run_id: run_id.to_owned(),
            ir_digest: __LB_IR_DIGEST.to_owned(),
            exit_code: ::lean_bridge_runtime::oracle::ExitCode::RuntimeOrIpcError.as_i32(),
            passed: false,
            fixture_cases_executed: 0,
            random_valid_cases_executed: 0,
            random_rejected_cases: 0,
            exhaustive_valid_cases_executed: 0,
            exhaustive_rejected_cases: 0,
            event_counts: ::std::collections::BTreeMap::new(),
            result_counts: ::lean_bridge_runtime::record::ResultCounts::default(),
            duration_ms: 0,
            seed,
            rng_algorithm: "ChaCha".to_owned(),
            failure_code: ::std::option::Option::None,
            case_file: ::std::option::Option::None,
            coverage: ::std::option::Option::None,
        },
    };
    if let ::std::result::Result::Ok(path) =
        ::lean_bridge_runtime::record::completion_json_path(artifact_dir, run_id)
    {
        let _ = ::lean_bridge_runtime::record::write_json_atomic(&path, &record);
    }
}

#[test]
fn lean_bridge_conformance() {
    let oracle_bin = match ::std::env::var_os("LEAN_BRIDGE_ORACLE_BIN") {
        ::std::option::Option::Some(v) if !v.is_empty() => ::std::path::PathBuf::from(v),
        _ => {
            panic!(
                "[lean-bridge exit=6] LEAN_BRIDGE_ORACLE_BIN is not set.\n\
                 Generated conformance tests require a Lean oracle process.\n\
                 Run `lean-bridge verify` to execute them, or exclude this test during plain `cargo test` (for example: `cargo test -- --skip lean_bridge_conformance`)."
            );
        }
    };

    let run_id = __lb_opt_env_utf8("LEAN_BRIDGE_RUN_ID")
        .unwrap_or_else(|| "manual".to_owned());
    if let ::std::result::Result::Err(err) =
        ::lean_bridge_runtime::record::validate_safe_artifact_id("run_id", &run_id)
    {
        panic!("[lean-bridge exit=4] invalid LEAN_BRIDGE_RUN_ID: {err}");
    }

    let proptest_cases = __lb_parse_opt_u32("LEAN_BRIDGE_PROPTEST_CASES")
        .unwrap_or(__LB_PROPTEST_CASES);
    let max_rejects = __lb_parse_opt_u32("LEAN_BRIDGE_MAX_REJECTS")
        .unwrap_or(__LB_MAX_REJECTS);
    let max_shrink_iters = __lb_parse_opt_u32("LEAN_BRIDGE_MAX_SHRINK_ITERS")
        .unwrap_or(__LB_MAX_SHRINK_ITERS);
    let seed = __lb_parse_opt_u64("LEAN_BRIDGE_SEED").unwrap_or(__LB_SEED);
    let oracle_timeout_ms = __lb_parse_opt_pos_u64("LEAN_BRIDGE_ORACLE_TIMEOUT_MS")
        .unwrap_or(__LB_ORACLE_TIMEOUT_MS);
    let test_timeout_ms = __lb_parse_opt_pos_u64("LEAN_BRIDGE_TEST_TIMEOUT_MS")
        .unwrap_or(__LB_TEST_TIMEOUT_MS);
    let verification_mode = match __lb_opt_env_utf8("LEAN_BRIDGE_VERIFICATION_MODE") {
        ::std::option::Option::Some(raw) => {
            match ::lean_bridge_runtime::coverage::VerificationMode::parse_str(&raw) {
                ::std::result::Result::Ok(m) => m,
                ::std::result::Result::Err(err) => {
                    panic!("[lean-bridge exit=4] invalid LEAN_BRIDGE_VERIFICATION_MODE='{raw}': {err}");
                }
            }
        }
        ::std::option::Option::None => {
            match ::lean_bridge_runtime::coverage::VerificationMode::parse_str(__LB_VERIFICATION_MODE) {
                ::std::result::Result::Ok(m) => m,
                ::std::result::Result::Err(err) => {
                    panic!("[lean-bridge exit=4] invalid __LB_VERIFICATION_MODE: {err}");
                }
            }
        }
    };
    let exhaustive_threshold = __lb_parse_opt_pos_u64("LEAN_BRIDGE_EXHAUSTIVE_THRESHOLD")
        .unwrap_or(__LB_EXHAUSTIVE_THRESHOLD);
    let replay_file = __lb_opt_env_path("LEAN_BRIDGE_REPLAY_FILE");

    let base_dir = match __lb_opt_env_path("LEAN_BRIDGE_BASE_DIR") {
        ::std::option::Option::Some(v) => v,
        ::std::option::Option::None => {
            let manifest_dir = ::std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
            if __LB_BASE_OFFSET.is_empty() {
                manifest_dir
            } else {
                manifest_dir.join(__LB_BASE_OFFSET)
            }
        }
    };

    let cases_path = match __lb_opt_env_path("LEAN_BRIDGE_CASES_FILE") {
        ::std::option::Option::Some(v) => v,
        ::std::option::Option::None => base_dir.join(__LB_CASES_REL_PATH),
    };
    let artifact_dir = match __lb_opt_env_path("LEAN_BRIDGE_ARTIFACT_DIR") {
        ::std::option::Option::Some(v) => v,
        ::std::option::Option::None => base_dir.join("target/lean-bridge"),
    };

    let mut oracle_cfg = ::lean_bridge_runtime::oracle::OracleConfig::new(
        oracle_bin,
        __LB_TARGET_ID,
        __LB_IR_DIGEST,
    );
    oracle_cfg.timeout = ::std::time::Duration::from_millis(oracle_timeout_ms);
    oracle_cfg.test_timeout = ::std::time::Duration::from_millis(test_timeout_ms);
    if let ::std::option::Option::Some(cwd) = __lb_opt_env_path("LEAN_BRIDGE_ORACLE_CWD") {
        oracle_cfg.cwd = ::std::option::Option::Some(cwd);
    }

    let mut oracle = match ::lean_bridge_runtime::oracle::OracleClient::spawn(oracle_cfg) {
        ::std::result::Result::Ok(client) => client,
        ::std::result::Result::Err(err) => {
            __lb_write_exit6_completion(&artifact_dir, &run_id, seed, ::std::option::Option::None);
            panic!("[lean-bridge exit=6] failed to start Lean oracle: {err}");
        }
    };

    let mut dep_versions = ::std::collections::BTreeMap::new();
    dep_versions.insert(
        env!("CARGO_PKG_NAME").to_owned(),
        env!("CARGO_PKG_VERSION").to_owned(),
    );
    if let ::std::result::Result::Ok(v) = ::std::env::var("LEAN_BRIDGE_PROPTEST_VERSION") {
        if !v.trim().is_empty() {
            dep_versions.insert("proptest".to_owned(), v);
        }
    }
    if let ::std::result::Result::Ok(v) = ::std::env::var("LEAN_BRIDGE_LEAN_VERSION") {
        if !v.trim().is_empty() {
            dep_versions.insert("lean".to_owned(), v);
        }
    }

    let report = match replay_file {
        ::std::option::Option::Some(replay_path) => {
            let mut replay_cfg = ::lean_bridge_runtime::harness::ReplayConfig::new(
                __LB_TARGET_ID,
                &run_id,
                __LB_IR_DIGEST,
                replay_path,
            );
            replay_cfg.fallback_seed = seed;
            replay_cfg.artifact_dir = artifact_dir.clone();
            replay_cfg.dependency_versions = dep_versions;
            ::lean_bridge_runtime::harness::run_replay(
                &replay_cfg,
                &__LbCodec,
                &mut oracle,
                __lb_transition,
            )
        }
        ::std::option::Option::None => {
            let mut harness_cfg = ::lean_bridge_runtime::harness::HarnessConfig::new(
                __LB_TARGET_ID,
                &run_id,
                __LB_IR_DIGEST,
                cases_path,
            );
            harness_cfg.required_event_tags = ::std::vec!["Assign".to_owned(), "Start".to_owned(), "Pause".to_owned(), "Resume".to_owned(), "Complete".to_owned(), "Fail".to_owned(), "Cancel".to_owned()];
            harness_cfg.proptest_cases = proptest_cases;
            harness_cfg.max_rejects = max_rejects;
            harness_cfg.max_shrink_iters = max_shrink_iters;
            harness_cfg.seed = seed;
            harness_cfg.artifact_dir = artifact_dir.clone();
            harness_cfg.dependency_versions = dep_versions;
            harness_cfg.coverage_spec = ::std::option::Option::Some(
                __lb_coverage_spec(verification_mode, exhaustive_threshold),
            );

            let strategy = (state_strategy(), event_strategy());
            ::lean_bridge_runtime::harness::run_harness_with_enumerator(
                &harness_cfg,
                &__LbCodec,
                &mut oracle,
                strategy,
                || __lb_enum_State(),
                || __lb_enum_Event(),
                __lb_transition,
            )
        }
    };

    if report.exit_code != ::lean_bridge_runtime::oracle::ExitCode::Success {
        let _ = oracle.shutdown();
        panic!(
            "[lean-bridge exit={}] {}",
            report.exit_code.as_i32(),
            report.diagnostic
        );
    }

    if let ::std::result::Result::Err(err) = oracle.shutdown() {
        __lb_write_exit6_completion(
            &artifact_dir,
            &run_id,
            seed,
            report.completion.as_ref(),
        );
        panic!("[lean-bridge exit=6] oracle shutdown failed after test run: {err}");
    }
}
