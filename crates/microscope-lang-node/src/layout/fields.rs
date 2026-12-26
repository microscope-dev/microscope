//! V8 heap-object field offset identifiers.

macro_rules! entries {
    ($(#[$meta:meta])* $kind:ident { $($(#[$doc:meta])* $variant:ident = $name:literal,)* }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        #[repr(u16)]
        pub enum $kind {
            $($(#[$doc])* $variant,)*
        }

        impl $kind {
            pub const ALL: &[Self] = &[$(Self::$variant,)*];
            pub const COUNT: usize = Self::ALL.len();

            #[must_use]
            pub const fn name(self) -> &'static str {
                match self {
                    $(Self::$variant => $name,)*
                }
            }

            #[must_use]
            pub fn named(name: &str) -> Option<Self> {
                let found = Self::ALL.iter().copied().find(|entry| entry.name() == name);
                debug_assert!(
                    found.is_none_or(|found| Self::ALL
                        .iter()
                        .skip(found.index() + 1)
                        .all(|entry| entry.name() != name)),
                    "{found:?} shares its name with a later {}",
                    stringify!($kind),
                );
                found
            }

            pub(super) const fn index(self) -> usize {
                self as usize
            }
        }

        const _: () = assert!(
            $kind::COUNT <= u16::MAX as usize + 1,
            "a layout's entries outnumber their u16 discriminants",
        );

        #[expect(
            clippy::indexing_slicing,
            reason = "evaluated at compile time, where an index out of bounds fails the build"
        )]
        const _: () = {
            let mut at = 0;
            while at < $kind::COUNT {
                assert!(
                    $kind::ALL[at].index() == at,
                    "a layout entry's index is not its place in ALL",
                );
                at += 1;
            }
        };
    };
}

entries! {
    /// A field of one of V8's heap objects by byte offset from its untagged address.
    ///
    /// Named `Class::Field` as Torque's `GetFieldAddress` readers spell it;
    /// where Torque renamed a field, the entry has the newest name.
    Field {
        HeapObjectMap = "HeapObject::Map",

        StringLength = "String::Length",
        ConsStringFirst = "ConsString::First",
        ConsStringSecond = "ConsString::Second",
        SlicedStringParent = "SlicedString::Parent",
        SlicedStringOffset = "SlicedString::Offset",
        ThinStringActual = "ThinString::Actual",
        SymbolDescription = "Symbol::Description",
        ExternalStringResource = "ExternalString::Resource",
        ExternalStringResourceData = "ExternalString::ResourceData",
        SeqOneByteStringChars = "SeqOneByteString::Chars",
        SeqTwoByteStringChars = "SeqTwoByteString::Chars",

        ContextLength = "Context::Length",
        ContextElements = "Context::Elements",
        ContextCellTaggedValue = "ContextCell::TaggedValue",
        ContextCellState = "ContextCell::State",
        ContextCellDoubleValue = "ContextCell::DoubleValue",
        FixedArrayBaseLength = "FixedArrayBase::Length",
        FixedArrayObjects = "FixedArray::Objects",
        TrustedFixedArrayLength = "TrustedFixedArray::Length",
        TrustedFixedArrayObjects = "TrustedFixedArray::Objects",
        ProtectedFixedArrayLength = "ProtectedFixedArray::Length",
        ProtectedFixedArrayObjects = "ProtectedFixedArray::Objects",

        /// A byte array's bytes: `ByteArray::Bytes` in 12.4.
        ByteArrayValues = "ByteArray::Values",
        TrustedByteArrayLength = "TrustedByteArray::Length",

        /// `TrustedByteArray::Bytes` in 12.4.
        TrustedByteArrayValues = "TrustedByteArray::Values",

        MapInstanceSizeInWords = "Map::InstanceSizeInWords",
        MapInobjectPropertiesStartOrConstructorFunctionIndex =
            "Map::InobjectPropertiesStartOrConstructorFunctionIndex",
        MapInstanceType = "Map::InstanceType",
        MapBitField = "Map::BitField",
        MapBitField2 = "Map::BitField2",
        MapBitField3 = "Map::BitField3",
        MapPrototype = "Map::Prototype",
        MapConstructorOrBackPointerOrNativeContext = "Map::ConstructorOrBackPointerOrNativeContext",
        MapInstanceDescriptors = "Map::InstanceDescriptors",
        MapUsedOrUnusedInstanceSizeInWords = "Map::UsedOrUnusedInstanceSizeInWords",

        /// An object's out-of-object properties: a `PropertyArray`, a
        /// dictionary when its map is a dictionary map, or its hash.
        JSReceiverPropertiesOrHash = "JSReceiver::PropertiesOrHash",
        JSObjectElements = "JSObject::Elements",
        NameRawHashField = "Name::RawHashField",

        /// A map's own descriptors, each `prop_desc_size` words from
        /// `Descriptors`: its key, its details, and its value.
        DescriptorArrayNumberOfAllDescriptors = "DescriptorArray::NumberOfAllDescriptors",
        DescriptorArrayNumberOfDescriptors = "DescriptorArray::NumberOfDescriptors",
        DescriptorArrayDescriptors = "DescriptorArray::Descriptors",
        PropertyArrayLengthAndHash = "PropertyArray::LengthAndHash",
        PropertyArrayObjects = "PropertyArray::Objects",
        AccessorInfoName = "AccessorInfo::Name",

        /// The name an API constructor's template gives its instances, a
        /// string or undefined.
        FunctionTemplateInfoClassName = "FunctionTemplateInfo::ClassName",
        SwissNameDictionaryHash = "SwissNameDictionary::Hash",
        SwissNameDictionaryCapacity = "SwissNameDictionary::Capacity",
        SwissNameDictionaryMetaTable = "SwissNameDictionary::MetaTable",
        SwissNameDictionaryDataTable = "SwissNameDictionary::DataTable",
        WeakFixedArrayLength = "WeakFixedArray::Length",
        WeakFixedArrayObjects = "WeakFixedArray::Objects",

        /// From 13.6.
        TrustedWeakFixedArrayLength = "TrustedWeakFixedArray::Length",
        TrustedWeakFixedArrayObjects = "TrustedWeakFixedArray::Objects",

        /// A function's code, through 12.4; from 13.6 a function has its
        /// [`Field::JSFunctionDispatchHandle`] instead.
        JSFunctionCode = "JSFunction::Code",
        JSFunctionDispatchHandle = "JSFunction::DispatchHandle",
        JSFunctionSharedFunctionInfo = "JSFunction::SharedFunctionInfo",
        JSFunctionContext = "JSFunction::Context",
        JSFunctionFeedbackCell = "JSFunction::FeedbackCell",
        FeedbackCellValue = "FeedbackCell::Value",

        /// From 13.6.
        FeedbackCellDispatchHandle = "FeedbackCell::DispatchHandle",

        /// A function's feedback: `Length` slots from `RawFeedbackSlots`,
        /// among them, as weak references to `CodeWrapper`s, the code its
        /// loops entered on stack replacement (OSR), which `OsrState`'s
        /// bits say may be cached.
        FeedbackVectorLength = "FeedbackVector::Length",
        FeedbackVectorOsrState = "FeedbackVector::OsrState",
        FeedbackVectorFlags = "FeedbackVector::Flags",

        /// 12.4 only.
        FeedbackVectorMaybeOptimizedCode = "FeedbackVector::MaybeOptimizedCode",
        FeedbackVectorRawFeedbackSlots = "FeedbackVector::RawFeedbackSlots",

        /// A function's bytecode or the like, through 12.4; from 13.6 it
        /// is split into the trusted and the untrusted function data.
        SharedFunctionInfoFunctionData = "SharedFunctionInfo::FunctionData",
        SharedFunctionInfoTrustedFunctionData = "SharedFunctionInfo::TrustedFunctionData",
        SharedFunctionInfoUntrustedFunctionData = "SharedFunctionInfo::UntrustedFunctionData",
        SharedFunctionInfoNameOrScopeInfo = "SharedFunctionInfo::NameOrScopeInfo",
        SharedFunctionInfoOuterScopeInfoOrFeedbackMetadata =
            "SharedFunctionInfo::OuterScopeInfoOrFeedbackMetadata",
        SharedFunctionInfoScript = "SharedFunctionInfo::Script",
        SharedFunctionInfoLength = "SharedFunctionInfo::Length",
        SharedFunctionInfoFormalParameterCount = "SharedFunctionInfo::FormalParameterCount",
        SharedFunctionInfoFunctionTokenOffset = "SharedFunctionInfo::FunctionTokenOffset",
        SharedFunctionInfoFlags = "SharedFunctionInfo::Flags",
        SharedFunctionInfoFlags2 = "SharedFunctionInfo::Flags2",
        SharedFunctionInfoFunctionLiteralId = "SharedFunctionInfo::FunctionLiteralId",
        SharedFunctionInfoUniqueId = "SharedFunctionInfo::UniqueId",

        /// From 13.6, the shared function info a trusted object's wrapper
        /// points to.
        SharedFunctionInfoWrapperSharedInfo = "SharedFunctionInfoWrapper::SharedInfo",

        UncompiledDataInferredName = "UncompiledData::InferredName",
        UncompiledDataStartPosition = "UncompiledData::StartPosition",
        UncompiledDataEndPosition = "UncompiledData::EndPosition",
        InterpreterDataBytecodeArray = "InterpreterData::BytecodeArray",
        BytecodeWrapperBytecode = "BytecodeWrapper::Bytecode",

        BytecodeArrayLength = "BytecodeArray::Length",
        BytecodeArrayWrapper = "BytecodeArray::Wrapper",
        BytecodeArraySourcePositionTable = "BytecodeArray::SourcePositionTable",
        BytecodeArrayHandlerTable = "BytecodeArray::HandlerTable",
        BytecodeArrayConstantPool = "BytecodeArray::ConstantPool",
        BytecodeArrayFrameSize = "BytecodeArray::FrameSize",
        BytecodeArrayParameterSize = "BytecodeArray::ParameterSize",
        BytecodeArrayBytes = "BytecodeArray::Bytes",

        ScopeInfoFlags = "ScopeInfo::Flags",
        ScopeInfoParameterCount = "ScopeInfo::ParameterCount",
        ScopeInfoContextLocalCount = "ScopeInfo::ContextLocalCount",

        /// From 13.6; 12.4 keeps a scope's positions among its slices.
        ScopeInfoPositionInfo = "ScopeInfo::PositionInfo",
        ScopeInfoModuleVariableCount = "ScopeInfo::ModuleVariableCount",

        ScriptSource = "Script::Source",
        ScriptName = "Script::Name",
        ScriptLineOffset = "Script::LineOffset",
        ScriptColumnOffset = "Script::ColumnOffset",
        ScriptScriptType = "Script::ScriptType",
        ScriptLineEnds = "Script::LineEnds",
        ScriptId = "Script::Id",
        ScriptEvalFromSharedOrWrappedArguments = "Script::EvalFromSharedOrWrappedArguments",
        ScriptEvalFromPosition = "Script::EvalFromPosition",

        /// The script's functions' shared infos: `Script::SharedFunctionInfos`
        /// in 12.4.
        ScriptInfos = "Script::Infos",
        ScriptFlags = "Script::Flags",
        ScriptSourceUrl = "Script::SourceUrl",
        ScriptSourceMappingUrl = "Script::SourceMappingUrl",

        /// A code object's fields, from `CODE_DATA_FIELDS` in `code.h`,
        /// which Torque has no readers of, as the release configuration
        /// lays them out. Optimized code's deoptimization data, or a
        /// baseline code's bytecode or interpreter data.
        CodeDeoptimizationDataOrInterpreterData = "Code::DeoptimizationDataOrInterpreterData",

        /// The source position table, or a baseline code's bytecode offset
        /// table; `Smi::zero()` for an embedded builtin's.
        CodePositionTable = "Code::PositionTable",
        CodeWrapper = "Code::Wrapper",
        CodeInstructionStream = "Code::InstructionStream",
        InstructionStreamCode = "InstructionStream::Code",
        InstructionStreamInstructions = "InstructionStream::Instructions",

        /// Where a code object's instructions begin and how long they are,
        /// and its flags, which hold its kind.
        CodeInstructionStart = "Code::InstructionStart",

        /// From 13.6.
        CodeDispatchHandle = "Code::DispatchHandle",
        CodeFlags = "Code::Flags",
        CodeInstructionSize = "Code::InstructionSize",
        CodeMetadataSize = "Code::MetadataSize",
        CodeInlinedBytecodeSize = "Code::InlinedBytecodeSize",
        CodeOsrOffset = "Code::OsrOffset",
        CodeHandlerTableOffset = "Code::HandlerTableOffset",

        /// From 13.6.
        CodeParameterCount = "Code::ParameterCount",

        /// The builtin the code is, a 16-bit number; -1 for none.
        CodeBuiltinId = "Code::BuiltinId",

        /// The code a wrapper points to, as an OSR slot's weak reference
        /// does: from `CodeWrapper`'s `FIELD_LIST` in `code.h`.
        CodeWrapperCode = "CodeWrapper::Code",

        /// A heap number's double.
        HeapNumberValue = "HeapNumber::Value",

        /// An oddball's kind, one of the `Oddball::k` constants.
        OddballKind = "Oddball::Kind",

        /// A symbol's flags, its `Symbol::` bit fields.
        SymbolFlags = "Symbol::Flags",

        /// A `BigInt`'s 32-bit bit field, its sign and its length in digits
        /// (`BigIntBase::SignBits` and `LengthBits`), and its 64-bit
        /// digits, least significant first; from `bigint.h`, which Torque
        /// has no readers of.
        BigIntBaseBitfield = "BigIntBase::Bitfield",
        BigIntBaseDigits = "BigIntBase::Digits",

        JSArrayLength = "JSArray::Length",

        /// A double array's doubles: `FixedDoubleArray::Floats` in 12.4.
        FixedDoubleArrayValues = "FixedDoubleArray::Values",

        JSDateValue = "JSDate::Value",
        JSRegExpSource = "JSRegExp::Source",
        JSRegExpFlags = "JSRegExp::Flags",
        JSPromiseReactionsOrResult = "JSPromise::ReactionsOrResult",
        JSPromiseFlags = "JSPromise::Flags",
        JSTypedArrayExternalPointer = "JSTypedArray::ExternalPointer",
        JSTypedArrayBasePointer = "JSTypedArray::BasePointer",
        JSArrayBufferViewBuffer = "JSArrayBufferView::Buffer",
        JSArrayBufferViewBitField = "JSArrayBufferView::BitField",
        JSArrayBufferViewRawByteLength = "JSArrayBufferView::RawByteLength",
        JSArrayBufferViewRawByteOffset = "JSArrayBufferView::RawByteOffset",
        JSArrayBufferBackingStore = "JSArrayBuffer::BackingStore",
        JSArrayBufferBitField = "JSArrayBuffer::BitField",
        JSArrayBufferRawByteLength = "JSArrayBuffer::RawByteLength",
        JSArrayBufferRawMaxByteLength = "JSArrayBuffer::RawMaxByteLength",
        JSPrimitiveWrapperValue = "JSPrimitiveWrapper::Value",
        JSProxyTarget = "JSProxy::Target",
        JSProxyHandler = "JSProxy::Handler",
        JSBoundFunctionBoundTargetFunction = "JSBoundFunction::BoundTargetFunction",
        JSBoundFunctionBoundThis = "JSBoundFunction::BoundThis",
        JSBoundFunctionBoundArguments = "JSBoundFunction::BoundArguments",
        JSCollectionTable = "JSCollection::Table",
        JSWeakCollectionTable = "JSWeakCollection::Table",
        JSFunctionPrototypeOrInitialMap = "JSFunction::PrototypeOrInitialMap",
        JSGlobalObjectGlobalProxy = "JSGlobalObject::GlobalProxy",

        /// Through 13.6: a `FixedArray` of `CallSiteInfo`s, or the
        /// formatted stack once `error.stack` was read.
        ErrorStackDataCallSiteInfosOrFormattedStack =
            "ErrorStackData::CallSiteInfosOrFormattedStack",

        /// In 12.4, a nonnegative Smi caps the application's stack;
        /// a negative Smi caps only the inspector's stack. A `FixedArray`
        /// means V8 has already applied the application's limit.
        ErrorStackDataLimitOrStackFrameInfos = "ErrorStackData::LimitOrStackFrameInfos",

        /// From 14.6, in its place (a change Node makes to V8): the
        /// formatted stack, any value but a `FixedArray`, or a `FixedArray`
        /// of the raw data `CallSiteInfo`s are made from
        /// (`debug-objects.tq`). Frame `i` is the
        /// [`Constant::CallSiteInfoRawCount`] elements from
        /// `i * CallSiteInfoRawCount`, and the array ends with the last
        /// frame. By `CallSiteInfo::Fields` index, a frame holds its code (a
        /// `CodeWrapper`, a `BytecodeWrapper`, or undefined), receiver,
        /// function, offset (a Smi), parameters, and last its `CallSiteInfo`
        /// flags (a Smi). With `IsDeferredBaselineFrameBit` set, the code is
        /// baseline code's wrapper and the offset is a pc offset into its
        /// instructions rather than a bytecode offset.
        ErrorStackDataRawDataForCallSiteInfosOrFormattedStack =
            "ErrorStackData::RawDataForCallSiteInfosOrFormattedStack",

        CallSiteInfoReceiverOrInstance = "CallSiteInfo::ReceiverOrInstance",
        CallSiteInfoFunction = "CallSiteInfo::Function",
        CallSiteInfoCodeObject = "CallSiteInfo::CodeObject",
        CallSiteInfoCodeOffsetOrSourcePosition = "CallSiteInfo::CodeOffsetOrSourcePosition",
        CallSiteInfoFlags = "CallSiteInfo::Flags",
        CallSiteInfoParameters = "CallSiteInfo::Parameters",
        ScriptContextTableLength = "ScriptContextTable::Length",
        ScriptContextTableCapacity = "ScriptContextTable::Capacity",
        ScriptContextTableNamesToContextIndex = "ScriptContextTable::NamesToContextIndex",
        ScriptContextTableObjects = "ScriptContextTable::Objects",
        PropertyCellName = "PropertyCell::Name",
        PropertyCellValue = "PropertyCell::Value",
        PropertyCellPropertyDetailsRaw = "PropertyCell::PropertyDetailsRaw",

        /// An accessor pair's getter and setter; 14.6's from `struct.h`,
        /// which Torque has no readers of.
        AccessorPairGetter = "AccessorPair::Getter",
        AccessorPairSetter = "AccessorPair::Setter",

        JSGeneratorObjectFunction = "JSGeneratorObject::Function",
        JSGeneratorObjectContext = "JSGeneratorObject::Context",
        JSGeneratorObjectReceiver = "JSGeneratorObject::Receiver",
        JSGeneratorObjectContinuation = "JSGeneratorObject::Continuation",
        JSGeneratorObjectParametersAndRegisters = "JSGeneratorObject::ParametersAndRegisters",
        JSAsyncFunctionObjectPromise = "JSAsyncFunctionObject::Promise",
        JSExternalObjectValue = "JSExternalObject::Value",

        /// What an await chain is read from (`js-generator.tq`,
        /// `promise.tq`): a suspended generator's bytecode offset, a Smi
        /// from the bytecode array's tagged address; from 14.6, the
        /// closures an async function reuses at each await; an async
        /// generator's queue of requests, and each request's promise; a
        /// promise reaction's next reaction, handlers, and the promise it
        /// settles; and a capability's promise.
        JSGeneratorObjectInputOrDebugPos = "JSGeneratorObject::InputOrDebugPos",
        JSAsyncFunctionObjectAwaitResolveClosure = "JSAsyncFunctionObject::AwaitResolveClosure",
        JSAsyncFunctionObjectAwaitRejectClosure = "JSAsyncFunctionObject::AwaitRejectClosure",
        JSAsyncGeneratorObjectQueue = "JSAsyncGeneratorObject::Queue",
        AsyncGeneratorRequestPromise = "AsyncGeneratorRequest::Promise",
        PromiseReactionNext = "PromiseReaction::Next",
        PromiseReactionRejectHandler = "PromiseReaction::RejectHandler",
        PromiseReactionFulfillHandler = "PromiseReaction::FulfillHandler",
        PromiseReactionPromiseOrCapability = "PromiseReaction::PromiseOrCapability",
        PromiseCapabilityPromise = "PromiseCapability::Promise",
        /// The data an API function's template passes its callback: for a
        /// Node-API function, a `JSExternalObject` holding its bundle.
        FunctionTemplateInfoCallbackData = "FunctionTemplateInfo::CallbackData",
    }
}

pub(super) use entries;
