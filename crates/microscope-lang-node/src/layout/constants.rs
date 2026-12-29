//! V8 postmortem and Torque constant identifiers.

microscope_primitives::define_string_entries! {
    /// A V8 constant that no object holds.
    ///
    /// Covers exported binary constants (without `v8dbg_`), Torque
    /// `instance-types.h` instance types, and `Class::FieldBits::kShift` /
    /// `::kMask` bit-field descriptors from `bit-fields.h`.
    u16, Constant {
        /// Where a JavaScript frame keeps each of these, from its frame
        /// pointer; negative below it.
        OffFpFunction = "off_fp_function",
        OffFpContext = "off_fp_context",
        OffFpContextOrFrameType = "off_fp_context_or_frame_type",
        OffFpBytecodeArray = "off_fp_bytecode_array",
        OffFpBytecodeOffset = "off_fp_bytecode_offset",

        /// The number of each type of frame, as a typed frame's marker
        /// holds it; a type a version does not have is absent.
        FrameApiAccessorExit = "frametype_ApiAccessorExitFrame",
        FrameApiCallbackExit = "frametype_ApiCallbackExitFrame",
        FrameApiConstructExit = "frametype_ApiConstructExitFrame",
        FrameApiIndexedAccessorExit = "frametype_ApiIndexedAccessorExitFrame",
        FrameApiNamedAccessorExit = "frametype_ApiNamedAccessorExitFrame",
        FrameBuiltinExit = "frametype_BuiltinExitFrame",
        FrameConstructEntry = "frametype_ConstructEntryFrame",
        FrameCWasmEntry = "frametype_CWasmEntryFrame",
        FrameEntry = "frametype_EntryFrame",
        FrameExit = "frametype_ExitFrame",
        FrameJsToWasm = "frametype_JsToWasmFrame",
        FrameStackSwitch = "frametype_StackSwitchFrame",

        /// Optimized code's frame: `TurbofanFrame` in 12.4, then
        /// `TurbofanJSFrame`.
        FrameTurbofan = "frametype_TurbofanFrame",
        FrameWasmDebugBreak = "frametype_WasmDebugBreakFrame",
        FrameWasmExit = "frametype_WasmExitFrame",
        FrameWasm = "frametype_WasmFrame",
        FrameWasmJspi = "frametype_WasmJspiFrame",
        FrameWasmLiftoffSetup = "frametype_WasmLiftoffSetupFrame",
        FrameWasmSegmentStart = "frametype_WasmSegmentStartFrame",
        FrameWasmStackEntry = "frametype_WasmStackEntryFrame",
        FrameWasmStackExit = "frametype_WasmStackExitFrame",
        FrameWasmToJs = "frametype_WasmToJsFrame",
        FrameWasmToJsFunction = "frametype_WasmToJsFunctionFrame",

        HeapObjectTag = "HeapObjectTag",
        HeapObjectTagMask = "HeapObjectTagMask",
        SmiTag = "SmiTag",
        SmiTagMask = "SmiTagMask",
        SmiShiftSize = "SmiShiftSize",
        TaggedSize = "TaggedSize",

        /// How a string's instance type tells its encoding and
        /// representation.
        StringEncodingMask = "StringEncodingMask",
        StringRepresentationMask = "StringRepresentationMask",
        SeqStringTag = "SeqStringTag",
        ConsStringTag = "ConsStringTag",
        SlicedStringTag = "SlicedStringTag",
        ThinStringTag = "ThinStringTag",
        ExternalStringTag = "ExternalStringTag",
        UncachedExternalStringMask = "internal::kUncachedExternalStringMask",
        UncachedExternalStringTag = "internal::kUncachedExternalStringTag",
        OneByteStringTag = "OneByteStringTag",
        TwoByteStringTag = "TwoByteStringTag",
        FirstNonstringType = "FirstNonstringType",

        FirstJSFunctionType = "FirstJSFunctionType",
        LastJSFunctionType = "LastJSFunctionType",
        FirstContextType = "FirstContextType",
        LastContextType = "LastContextType",

        /// The kinds of an oddball, as its `kind` holds them.
        OddballUndefined = "OddballUndefined",
        OddballNull = "OddballNull",
        OddballTrue = "OddballTrue",
        OddballFalse = "OddballFalse",

        /// Where a code object's [`Field::CodeFlags`] keep its kind, and
        /// the kinds a JavaScript frame's code may be.
        CodeKindFieldMask = "CodeKindFieldMask",
        CodeKindFieldShift = "CodeKindFieldShift",
        CodeKindBaseline = "CodeKindBaseline",

        /// The slots of optimized code's deoptimization data; the shared
        /// info's is `SharedFunctionInfoIndex` in 12.4, then
        /// `WrappedSharedFunctionInfoIndex`.
        DeoptimizationDataLiteralArrayIndex = "DeoptimizationDataLiteralArrayIndex",

        /// A descriptor's words, from its descriptor array's
        /// [`Field::DescriptorArrayDescriptors`]: its key, its details,
        /// and its value, and how many words each descriptor has.
        PropDescKey = "prop_desc_key",
        PropDescDetails = "prop_desc_details",
        PropDescValue = "prop_desc_value",
        PropDescSize = "prop_desc_size",

        /// The bits of a property's details, a Smi: its kind, where its
        /// value is, the field it is in, its representation, and its
        /// attributes.
        PropKindAccessor = "prop_kind_Accessor",
        PropKindMask = "prop_kind_mask",
        PropLocationDescriptor = "prop_location_Descriptor",
        PropLocationMask = "prop_location_mask",
        PropLocationShift = "prop_location_shift",
        PropIndexMask = "prop_index_mask",
        PropIndexShift = "prop_index_shift",
        PropAttributesDontEnum = "prop_attributes_DONT_ENUM",
        PropAttributesMask = "prop_attributes_mask",
        PropAttributesShift = "prop_attributes_shift",

        /// Where [`Field::MapBitField3`] says a map is a dictionary map and
        /// how many of its descriptors are its own.
        BitField3IsDictionaryMapShift = "bit_field3_is_dictionary_map_shift",
        BitField3NumberOfOwnDescriptorsMask = "bit_field3_number_of_own_descriptors_mask",
        BitField3NumberOfOwnDescriptorsShift = "bit_field3_number_of_own_descriptors_shift",

        /// A dictionary's slots, in words from its first element.
        NameDictionaryShapeEntrySize = "namedictionaryshape_entry_size",
        NameDictionaryShapePrefixSize = "namedictionaryshape_prefix_size",
        GlobalDictionaryShapeEntrySize = "globaldictionaryshape_entry_size",
        NumberDictionaryShapeEntrySize = "numberdictionaryshape_entry_size",
        NumberDictionaryShapePrefixSize = "numberdictionaryshape_prefix_size",

        ScriptType = "SCRIPT_TYPE",
        SharedFunctionInfoType = "SHARED_FUNCTION_INFO_TYPE",

        /// From 13.6.
        BytecodeArrayType = "BYTECODE_ARRAY_TYPE",
        BytecodeWrapperType = "BYTECODE_WRAPPER_TYPE",
        ScopeInfoType = "SCOPE_INFO_TYPE",
        CodeType = "CODE_TYPE",
        InstructionStreamType = "INSTRUCTION_STREAM_TYPE",
        CodeAlignment = "internal::kCodeAlignment",
        InterpreterDataType = "INTERPRETER_DATA_TYPE",
        UncompiledDataWithPreparseDataType = "UNCOMPILED_DATA_WITH_PREPARSE_DATA_TYPE",
        UncompiledDataWithoutPreparseDataType = "UNCOMPILED_DATA_WITHOUT_PREPARSE_DATA_TYPE",
        FixedArrayType = "FIXED_ARRAY_TYPE",
        TrustedFixedArrayType = "TRUSTED_FIXED_ARRAY_TYPE",
        ProtectedFixedArrayType = "PROTECTED_FIXED_ARRAY_TYPE",
        ByteArrayType = "BYTE_ARRAY_TYPE",
        TrustedByteArrayType = "TRUSTED_BYTE_ARRAY_TYPE",
        OddballType = "ODDBALL_TYPE",
        HeapNumberType = "HEAP_NUMBER_TYPE",
        SymbolType = "SYMBOL_TYPE",
        NativeContextType = "NATIVE_CONTEXT_TYPE",
        FeedbackCellType = "FEEDBACK_CELL_TYPE",
        FeedbackVectorType = "FEEDBACK_VECTOR_TYPE",
        CodeWrapperType = "CODE_WRAPPER_TYPE",
        WeakFixedArrayType = "WEAK_FIXED_ARRAY_TYPE",

        /// From 13.6.
        TrustedWeakFixedArrayType = "TRUSTED_WEAK_FIXED_ARRAY_TYPE",
        DescriptorArrayType = "DESCRIPTOR_ARRAY_TYPE",
        StrongDescriptorArrayType = "STRONG_DESCRIPTOR_ARRAY_TYPE",
        PropertyArrayType = "PROPERTY_ARRAY_TYPE",
        NameDictionaryType = "NAME_DICTIONARY_TYPE",
        GlobalDictionaryType = "GLOBAL_DICTIONARY_TYPE",
        SwissNameDictionaryType = "SWISS_NAME_DICTIONARY_TYPE",
        AccessorInfoType = "ACCESSOR_INFO_TYPE",
        AccessorPairType = "ACCESSOR_PAIR_TYPE",
        JSObjectType = "JS_OBJECT_TYPE",
        JSObjectPrototypeType = "JS_OBJECT_PROTOTYPE_TYPE",

        /// The kinds of code, as [`Constant::CodeKindFieldMask`] of its
        /// flags holds them: `CODE_KIND_LIST`'s order in `code-kind.h`.
        /// Optimized code is `TURBOFAN` in 12.4, then `TURBOFAN_JS`.
        CodeKindMaglev = "CodeKind::MAGLEV",
        CodeKindTurbofanJS = "CodeKind::TURBOFAN_JS",

        /// The slots of optimized code's deoptimization data, from
        /// `deoptimization-data.h`, beside those the binary exports. From
        /// 13.6 the inlined functions' shared infos are among the
        /// protected literals.
        DeoptimizationDataFrameTranslationIndex = "DeoptimizationData::kFrameTranslationIndex",
        DeoptimizationDataFirstDeoptEntryIndex = "DeoptimizationData::kFirstDeoptEntryIndex",

        /// A deoptimization entry's slots from
        /// [`Constant::DeoptimizationDataFirstDeoptEntryIndex`], in a
        /// release build: entry `i`'s translation index, a Smi, is slot
        /// `kFirstDeoptEntryIndex + i * kDeoptEntrySize +
        /// kTranslationIndexOffset`.
        DeoptimizationDataDeoptEntrySize = "DeoptimizationData::kDeoptEntrySize",
        DeoptimizationDataTranslationIndexOffset = "DeoptimizationData::kTranslationIndexOffset",

        /// Optimized code's safepoint table, at its metadata's start, just
        /// past its instructions, and `Code::HandlerTableOffset` bytes long
        /// (`safepoint-table.h`): a header, then `length` entries, each its
        /// return pc's offset in `PcSize` bytes; with deoptimization data,
        /// its deoptimization index plus one in `DeoptIndexSize` bytes and
        /// its trampoline's pc plus one in `PcSize`; then its registers'
        /// bits in `RegisterIndexesSize`. All little-endian, the sizes in
        /// the header's entry configuration.
        SafepointTableLengthOffset = "SafepointTable::kLengthOffset",
        SafepointTableEntryConfigurationOffset = "SafepointTable::kEntryConfigurationOffset",
        SafepointTableHeaderSize = "SafepointTable::kHeaderSize",
        SafepointHasDeoptDataShift = "SafepointTable::HasDeoptDataField::kShift",
        SafepointHasDeoptDataMask = "SafepointTable::HasDeoptDataField::kMask",
        SafepointRegisterIndexesSizeShift = "SafepointTable::RegisterIndexesSizeField::kShift",
        SafepointRegisterIndexesSizeMask = "SafepointTable::RegisterIndexesSizeField::kMask",
        SafepointPcSizeShift = "SafepointTable::PcSizeField::kShift",
        SafepointPcSizeMask = "SafepointTable::PcSizeField::kMask",
        SafepointDeoptIndexSizeShift = "SafepointTable::DeoptIndexSizeField::kShift",
        SafepointDeoptIndexSizeMask = "SafepointTable::DeoptIndexSizeField::kMask",

        /// Maglev code's safepoint table (`maglev-safepoint-table.h`), as
        /// Turbofan's but for its header, and the bytes of its extra spill
        /// slots' count between an entry's deoptimization data and its
        /// registers.
        MaglevSafepointTableLengthOffset = "MaglevSafepointTable::kLengthOffset",
        MaglevSafepointTableEntryConfigurationOffset =
            "MaglevSafepointTable::kEntryConfigurationOffset",
        MaglevSafepointTableHeaderSize = "MaglevSafepointTable::kHeaderSize",
        MaglevSafepointTableNumPushedRegistersSize =
            "MaglevSafepointTable::num_pushed_registers_size",
        MaglevSafepointHasDeoptDataShift = "MaglevSafepointTable::HasDeoptDataField::kShift",
        MaglevSafepointHasDeoptDataMask = "MaglevSafepointTable::HasDeoptDataField::kMask",
        MaglevSafepointRegisterIndexesSizeShift =
            "MaglevSafepointTable::RegisterIndexesSizeField::kShift",
        MaglevSafepointRegisterIndexesSizeMask =
            "MaglevSafepointTable::RegisterIndexesSizeField::kMask",
        MaglevSafepointPcSizeShift = "MaglevSafepointTable::PcSizeField::kShift",
        MaglevSafepointPcSizeMask = "MaglevSafepointTable::PcSizeField::kMask",
        MaglevSafepointDeoptIndexSizeShift = "MaglevSafepointTable::DeoptIndexSizeField::kShift",
        MaglevSafepointDeoptIndexSizeMask = "MaglevSafepointTable::DeoptIndexSizeField::kMask",

        /// The bytecode offset of a function's entry, before its first
        /// bytecode (`globals.h`), and what a builtin continuation's
        /// translated bytecode offset adds to its builtin's id
        /// (`BytecodeOffset` in `utils.h`).
        FunctionEntryBytecodeOffset = "internal::kFunctionEntryBytecodeOffset",
        FirstBuiltinContinuationId = "BytecodeOffset::kFirstBuiltinContinuationId",

        /// The bit fields of a `SourcePosition`'s 64-bit value, and the
        /// inlining id of a position in no inlined function. The
        /// `InliningIdField` holds the inlining id plus one, so that 0 is
        /// `kNotInlined`; a script offset is valid only where
        /// `IsExternalField` is 0.
        SourcePositionIsExternalMask = "SourcePosition::IsExternalField::kMask",
        SourcePositionScriptOffsetShift = "SourcePosition::ScriptOffsetField::kShift",
        SourcePositionScriptOffsetMask = "SourcePosition::ScriptOffsetField::kMask",

        /// A hash table's slots before its prefix, in words from its first
        /// element (`hash-table.h`), and a name dictionary's own (its
        /// prefix and its entries', `dictionary.h`).
        HashTableNumberOfElementsIndex = "HashTableBase::kNumberOfElementsIndex",
        HashTableCapacityIndex = "HashTableBase::kCapacityIndex",
        HashTablePrefixStartIndex = "HashTableBase::kPrefixStartIndex",
        HashTableEntryKeyIndex = "HashTable::kEntryKeyIndex",
        NameDictionaryEntryValueIndex = "NameDictionary::kEntryValueIndex",
        NameDictionaryEntryDetailsIndex = "NameDictionary::kEntryDetailsIndex",

        /// The table a scope of many context locals keeps their names in,
        /// each name's value the Smi index of its local (`hash-table.h`).
        NameToIndexHashTableType = "NAME_TO_INDEX_HASH_TABLE_TYPE",
        NameToIndexPrefixSize = "NameToIndexShape::kPrefixSize",
        NameToIndexEntrySize = "NameToIndexShape::kEntrySize",
        NameToIndexEntryValueIndex = "NameToIndexShape::kEntryValueIndex",

        /// A name's raw hash field: the bits of its type, the type of a
        /// field that holds a hash, and where the hash begins above them
        /// (`name.h`).
        NameHashFieldTypeMask = "Name::HashFieldTypeBits::kMask",
        NameHashFieldTypeHash = "Name::HashFieldType::kHash",
        NameHashShift = "Name::HashBits::kShift",

        /// The bits of a `PropertyArray`'s `LengthAndHash` its length takes,
        /// the lowest.
        PropertyArrayLengthFieldSize = "PropertyArray::kLengthFieldSize",

        /// Where a function's map keeps its `name` descriptor while V8
        /// names the function from its `SharedFunctionInfo`, and the fewest
        /// own descriptors such a map has (`js-function.h`).
        JSFunctionNameDescriptorIndex = "JSFunction::kNameDescriptorIndex",
        JSFunctionMinDescriptorsForFastBindAndWrap = "JSFunction::kMinDescriptorsForFastBindAndWrap",

        /// How a weak reference is told from a strong one, and the value
        /// of a cleared one's low 32 bits (`v8-internal.h`, `globals.h`).
        WeakHeapObjectTag = "internal::kWeakHeapObjectTag",
        WeakHeapObjectMask = "internal::kWeakHeapObjectMask",
        ClearedWeakHeapObjectLower32 = "internal::kClearedWeakHeapObjectLower32",

        /// From 13.6, the JS dispatch table's entries (`globals.h`,
        /// `js-dispatch-table.h`): a handle shifted right by
        /// `kJSDispatchHandleShift` is its entry's index; an entry is
        /// `kJSDispatchTableEntrySize` bytes, whose word at
        /// `kCodeObjectOffset`, shifted right by `kObjectPointerShift`
        /// with `kHeapObjectTag` set, is its code, the bit it shifts into
        /// the tag's place being the entry's marking bit; the word's low
        /// bits under `kParameterCountMask` are the parameter count.
        JSDispatchTableEntrySize = "internal::kJSDispatchTableEntrySize",
        JSDispatchHandleShift = "internal::kJSDispatchHandleShift",
        JSDispatchEntryCodeObjectOffset = "JSDispatchEntry::kCodeObjectOffset",
        JSDispatchEntryObjectPointerShift = "JSDispatchEntry::kObjectPointerShift",

        /// The bit fields of [`Field::SharedFunctionInfoFlags`].
        SfiFunctionKindShift = "SharedFunctionInfo::FunctionKindBits::kShift",
        SfiFunctionKindMask = "SharedFunctionInfo::FunctionKindBits::kMask",
        SfiIsNativeMask = "SharedFunctionInfo::IsNativeBit::kMask",
        SfiIsClassConstructorMask = "SharedFunctionInfo::IsClassConstructorBit::kMask",
        SfiNameShouldPrintAsAnonymousMask =
            "SharedFunctionInfo::NameShouldPrintAsAnonymousBit::kMask",

        /// Through 13.6.
        ScopeHasNewTargetShift = "ScopeInfo::HasNewTargetBit::kShift",

        /// From 14.6.
        ScopeFunctionVariableShift = "ScopeInfo::FunctionVariableBits::kShift",
        ScopeFunctionVariableMask = "ScopeInfo::FunctionVariableBits::kMask",
        ScopeHasInferredFunctionNameMask = "ScopeInfo::HasInferredFunctionNameBit::kMask",
        ScopeHasContextExtensionSlotMask = "ScopeInfo::HasContextExtensionSlotBit::kMask",

        /// From 13.6.
        ScopeIsEmptyMask = "ScopeInfo::IsEmptyBit::kMask",

        /// From 14.6.
        ScopeHasContextCellsMask = "ScopeInfo::HasContextCellsBit::kMask",

        /// The bit fields of [`Field::ScriptFlags`].
        ScriptCompilationTypeShift = "Script::CompilationTypeBit::kShift",
        ScriptCompilationTypeMask = "Script::CompilationTypeBit::kMask",

        /// The compilation type of an `eval`'s script
        /// (`Script::CompilationType`, `script.h`).
        ScriptCompilationTypeEval = "Script::CompilationType::kEval",

        /// The instance types of JavaScript's values.
        HoleType = "HOLE_TYPE",
        BigIntBaseType = "BIG_INT_BASE_TYPE",
        JSArrayType = "JS_ARRAY_TYPE",
        FixedDoubleArrayType = "FIXED_DOUBLE_ARRAY_TYPE",
        NumberDictionaryType = "NUMBER_DICTIONARY_TYPE",
        JSDateType = "JS_DATE_TYPE",
        JSRegExpType = "JS_REG_EXP_TYPE",
        JSPromiseType = "JS_PROMISE_TYPE",
        JSTypedArrayType = "JS_TYPED_ARRAY_TYPE",
        JSArrayBufferType = "JS_ARRAY_BUFFER_TYPE",
        JSDataViewType = "JS_DATA_VIEW_TYPE",
        JSRabGsabDataViewType = "JS_RAB_GSAB_DATA_VIEW_TYPE",
        JSPrimitiveWrapperType = "JS_PRIMITIVE_WRAPPER_TYPE",
        JSProxyType = "JS_PROXY_TYPE",
        JSBoundFunctionType = "JS_BOUND_FUNCTION_TYPE",
        JSFunctionType = "JS_FUNCTION_TYPE",
        JSClassConstructorType = "JS_CLASS_CONSTRUCTOR_TYPE",
        JSMapType = "JS_MAP_TYPE",
        JSSetType = "JS_SET_TYPE",
        JSWeakMapType = "JS_WEAK_MAP_TYPE",
        JSWeakSetType = "JS_WEAK_SET_TYPE",
        JSErrorType = "JS_ERROR_TYPE",
        OrderedHashMapType = "ORDERED_HASH_MAP_TYPE",
        OrderedHashSetType = "ORDERED_HASH_SET_TYPE",
        ErrorStackDataType = "ERROR_STACK_DATA_TYPE",
        CallSiteInfoType = "CALL_SITE_INFO_TYPE",

        /// A `WeakMap`'s table, as Node's `overrideStackTrace` keeps one.
        EphemeronHashTableType = "EPHEMERON_HASH_TABLE_TYPE",
        JSGlobalObjectType = "JS_GLOBAL_OBJECT_TYPE",
        JSGlobalProxyType = "JS_GLOBAL_PROXY_TYPE",
        JSApiObjectType = "JS_API_OBJECT_TYPE",
        JSSpecialApiObjectType = "JS_SPECIAL_API_OBJECT_TYPE",
        JSArgumentsObjectType = "JS_ARGUMENTS_OBJECT_TYPE",
        JSAsyncFunctionObjectType = "JS_ASYNC_FUNCTION_OBJECT_TYPE",
        JSAsyncGeneratorObjectType = "JS_ASYNC_GENERATOR_OBJECT_TYPE",
        JSExternalObjectType = "JS_EXTERNAL_OBJECT_TYPE",
        PropertyCellType = "PROPERTY_CELL_TYPE",
        ScriptContextTableType = "SCRIPT_CONTEXT_TABLE_TYPE",
        EmbedderDataArrayType = "EMBEDDER_DATA_ARRAY_TYPE",
        ScriptContextType = "SCRIPT_CONTEXT_TYPE",
        ModuleContextType = "MODULE_CONTEXT_TYPE",
        WithContextType = "WITH_CONTEXT_TYPE",
        AwaitContextType = "AWAIT_CONTEXT_TYPE",

        /// 14.6's cell a context slot may keep a variable in; absent before 14.6.
        ContextCellType = "CONTEXT_CELL_TYPE",
        ContextCellStateConst = "ContextCell::kConst",
        ContextCellStateSmi = "ContextCell::kSmi",
        ContextCellStateInt32 = "ContextCell::kInt32",
        ContextCellStateFloat64 = "ContextCell::kFloat64",
        ContextCellStateDetached = "ContextCell::kDetached",

        /// The instance types `JSReceiver::class_name` and
        /// `GetConstructorHelper` tell apart.
        FunctionTemplateInfoType = "FUNCTION_TEMPLATE_INFO_TYPE",
        Tuple2Type = "TUPLE2_TYPE",
        WasmExportedFunctionDataType = "WASM_EXPORTED_FUNCTION_DATA_TYPE",
        JSArrayIteratorType = "JS_ARRAY_ITERATOR_TYPE",
        JSSharedStructType = "JS_SHARED_STRUCT_TYPE",
        JSSharedArrayType = "JS_SHARED_ARRAY_TYPE",
        JSAtomicsMutexType = "JS_ATOMICS_MUTEX_TYPE",
        JSAtomicsConditionType = "JS_ATOMICS_CONDITION_TYPE",

        /// The first and last instance types of a range, inclusive.
        FirstJSReceiverType = "FIRST_JS_RECEIVER_TYPE",
        LastJSReceiverType = "LAST_JS_RECEIVER_TYPE",
        FirstJSFunctionOrBoundFunctionOrWrappedFunctionType =
            "FIRST_JS_FUNCTION_OR_BOUND_FUNCTION_OR_WRAPPED_FUNCTION_TYPE",
        LastJSFunctionOrBoundFunctionOrWrappedFunctionType =
            "LAST_JS_FUNCTION_OR_BOUND_FUNCTION_OR_WRAPPED_FUNCTION_TYPE",
        FirstJSGeneratorObjectType = "FIRST_JS_GENERATOR_OBJECT_TYPE",
        LastJSGeneratorObjectType = "LAST_JS_GENERATOR_OBJECT_TYPE",
        FirstJSMapIteratorType = "FIRST_JS_MAP_ITERATOR_TYPE",
        LastJSMapIteratorType = "LAST_JS_MAP_ITERATOR_TYPE",
        FirstJSSetIteratorType = "FIRST_JS_SET_ITERATOR_TYPE",
        LastJSSetIteratorType = "LAST_JS_SET_ITERATOR_TYPE",
        FirstJSObjectType = "FIRST_JS_OBJECT_TYPE",
        LastJSObjectType = "LAST_JS_OBJECT_TYPE",

        /// The bits of [`Field::MapBitField`] and [`Field::MapBitField2`]:
        /// an object's elements kind is one of the `ElementsKind::` ones.
        MapIsCallableShift = "Map::IsCallableBit::kShift",
        MapIsCallableMask = "Map::IsCallableBit::kMask",
        MapHasNamedInterceptorShift = "Map::HasNamedInterceptorBit::kShift",
        MapHasNamedInterceptorMask = "Map::HasNamedInterceptorBit::kMask",
        MapHasIndexedInterceptorShift = "Map::HasIndexedInterceptorBit::kShift",
        MapHasIndexedInterceptorMask = "Map::HasIndexedInterceptorBit::kMask",
        MapIsAccessCheckNeededShift = "Map::IsAccessCheckNeededBit::kShift",
        MapIsAccessCheckNeededMask = "Map::IsAccessCheckNeededBit::kMask",
        MapElementsKindShift = "Map::ElementsKindBits::kShift",
        MapElementsKindMask = "Map::ElementsKindBits::kMask",
        MapNewTargetIsBaseShift = "Map::NewTargetIsBaseBit::kShift",
        MapNewTargetIsBaseMask = "Map::NewTargetIsBaseBit::kMask",

        /// The bit of [`Field::MapBitField3`] set on a prototype's map.
        MapIsPrototypeMapShift = "Map::IsPrototypeMapBit::kShift",
        MapIsPrototypeMapMask = "Map::IsPrototypeMapBit::kMask",

        /// The bits of [`Field::SymbolFlags`]. Through 13.6 a private
        /// symbol has `IsPrivateBit`, and a private name or brand its own
        /// bit too.
        SymbolIsPrivateMask = "Symbol::IsPrivateBit::kMask",

        /// From 14.6, the three are one `PrivateSymbolKind` (`name.h`):
        /// public; private and internal to V8; a private name, `#field`;
        /// or a class's private brand.
        SymbolPrivateSymbolKindShift = "Symbol::PrivateSymbolKindBits::kShift",
        SymbolPrivateSymbolKindMask = "Symbol::PrivateSymbolKindBits::kMask",
        PrivateSymbolKindPublic = "PrivateSymbolKind::kPublic",
        SymbolIsWellKnownSymbolMask = "Symbol::IsWellKnownSymbolBit::kMask",

        /// The bits of [`Field::BigIntBaseBitfield`] (`bigint.h`): the
        /// sign, set for a negative `BigInt`, and the number of digits.
        BigIntSignShift = "BigIntBase::SignBits::kShift",
        BigIntSignMask = "BigIntBase::SignBits::kMask",
        BigIntLengthShift = "BigIntBase::LengthBits::kShift",
        BigIntLengthMask = "BigIntBase::LengthBits::kMask",

        /// The bits of [`Field::JSPromiseFlags`]: its status is one of the
        /// `Promise::` states.
        JSPromiseStatusShift = "JSPromise::StatusBits::kShift",
        JSPromiseStatusMask = "JSPromise::StatusBits::kMask",

        /// The bits of [`Field::JSArrayBufferBitField`].
        JSArrayBufferWasDetachedShift = "JSArrayBuffer::WasDetachedBit::kShift",
        JSArrayBufferWasDetachedMask = "JSArrayBuffer::WasDetachedBit::kMask",
        JSArrayBufferIsSharedShift = "JSArrayBuffer::IsSharedBit::kShift",
        JSArrayBufferIsSharedMask = "JSArrayBuffer::IsSharedBit::kMask",
        JSArrayBufferIsResizableByJsShift = "JSArrayBuffer::IsResizableByJsBit::kShift",
        JSArrayBufferIsResizableByJsMask = "JSArrayBuffer::IsResizableByJsBit::kMask",

        /// The bits of [`Field::JSArrayBufferViewBitField`].
        JSArrayBufferViewIsLengthTrackingShift = "JSArrayBufferView::IsLengthTrackingBit::kShift",
        JSArrayBufferViewIsLengthTrackingMask = "JSArrayBufferView::IsLengthTrackingBit::kMask",
        JSArrayBufferViewIsBackedByRabShift = "JSArrayBufferView::IsBackedByRabBit::kShift",
        JSArrayBufferViewIsBackedByRabMask = "JSArrayBufferView::IsBackedByRabBit::kMask",

        /// The bits of [`Field::JSRegExpFlags`], a Smi.
        JSRegExpGlobalShift = "JSRegExp::GlobalBit::kShift",
        JSRegExpIgnoreCaseShift = "JSRegExp::IgnoreCaseBit::kShift",
        JSRegExpMultilineShift = "JSRegExp::MultilineBit::kShift",
        JSRegExpStickyShift = "JSRegExp::StickyBit::kShift",
        JSRegExpUnicodeShift = "JSRegExp::UnicodeBit::kShift",
        JSRegExpDotAllShift = "JSRegExp::DotAllBit::kShift",
        JSRegExpLinearShift = "JSRegExp::LinearBit::kShift",
        JSRegExpHasIndicesShift = "JSRegExp::HasIndicesBit::kShift",
        JSRegExpUnicodeSetsShift = "JSRegExp::UnicodeSetsBit::kShift",

        /// The bits of [`Field::CallSiteInfoFlags`], a Smi.
        CallSiteInfoIsWasmMask = "CallSiteInfo::IsWasmBit::kMask",
        CallSiteInfoIsAsmJsWasmMask = "CallSiteInfo::IsAsmJsWasmBit::kMask",
        CallSiteInfoIsConstructorMask = "CallSiteInfo::IsConstructorBit::kMask",
        CallSiteInfoIsAsyncMask = "CallSiteInfo::IsAsyncBit::kMask",
        CallSiteInfoIsBuiltinMask = "CallSiteInfo::IsBuiltinBit::kMask",
        CallSiteInfoIsSourcePositionComputedMask =
            "CallSiteInfo::IsSourcePositionComputedBit::kMask",

        /// From 14.6, set only in the raw data of
        /// [`Field::ErrorStackDataRawDataForCallSiteInfosOrFormattedStack`].
        CallSiteInfoIsDeferredBaselineFrameMask =
            "CallSiteInfo::IsDeferredBaselineFrameBit::kMask",

        /// From 14.6, where each of a raw frame's elements is
        /// (`CallSiteInfo::Fields`), and how many it has.
        CallSiteInfoRawCode = "CallSiteInfo::kCode",
        CallSiteInfoRawReceiver = "CallSiteInfo::kReceiver",
        CallSiteInfoRawFunction = "CallSiteInfo::kFunction",
        CallSiteInfoRawOffset = "CallSiteInfo::kOffset",
        CallSiteInfoRawFlags = "CallSiteInfo::kFlags",
        CallSiteInfoRawCount = "CallSiteInfo::kCount",

        /// The elements kinds (`elements-kind.h`), as
        /// [`Constant::MapElementsKindMask`] of a map's second bit field
        /// holds them; the typed arrays' are numbered in each version's
        /// `TYPED_ARRAYS` order.
        ElementsKindPackedSmi = "ElementsKind::PACKED_SMI_ELEMENTS",
        ElementsKindHoleySmi = "ElementsKind::HOLEY_SMI_ELEMENTS",
        ElementsKindPacked = "ElementsKind::PACKED_ELEMENTS",
        ElementsKindHoley = "ElementsKind::HOLEY_ELEMENTS",
        ElementsKindPackedDouble = "ElementsKind::PACKED_DOUBLE_ELEMENTS",
        ElementsKindHoleyDouble = "ElementsKind::HOLEY_DOUBLE_ELEMENTS",
        ElementsKindPackedNonextensible = "ElementsKind::PACKED_NONEXTENSIBLE_ELEMENTS",
        ElementsKindHoleyNonextensible = "ElementsKind::HOLEY_NONEXTENSIBLE_ELEMENTS",
        ElementsKindPackedSealed = "ElementsKind::PACKED_SEALED_ELEMENTS",
        ElementsKindHoleySealed = "ElementsKind::HOLEY_SEALED_ELEMENTS",
        ElementsKindPackedFrozen = "ElementsKind::PACKED_FROZEN_ELEMENTS",
        ElementsKindHoleyFrozen = "ElementsKind::HOLEY_FROZEN_ELEMENTS",
        ElementsKindSharedArray = "ElementsKind::SHARED_ARRAY_ELEMENTS",
        ElementsKindDictionary = "ElementsKind::DICTIONARY_ELEMENTS",
        ElementsKindFastSloppyArguments = "ElementsKind::FAST_SLOPPY_ARGUMENTS_ELEMENTS",
        ElementsKindSlowSloppyArguments = "ElementsKind::SLOW_SLOPPY_ARGUMENTS_ELEMENTS",
        ElementsKindFastStringWrapper = "ElementsKind::FAST_STRING_WRAPPER_ELEMENTS",
        ElementsKindSlowStringWrapper = "ElementsKind::SLOW_STRING_WRAPPER_ELEMENTS",
        ElementsKindUint8 = "ElementsKind::UINT8_ELEMENTS",
        ElementsKindInt8 = "ElementsKind::INT8_ELEMENTS",
        ElementsKindUint16 = "ElementsKind::UINT16_ELEMENTS",
        ElementsKindInt16 = "ElementsKind::INT16_ELEMENTS",
        ElementsKindUint32 = "ElementsKind::UINT32_ELEMENTS",
        ElementsKindInt32 = "ElementsKind::INT32_ELEMENTS",
        ElementsKindFloat32 = "ElementsKind::FLOAT32_ELEMENTS",
        ElementsKindFloat64 = "ElementsKind::FLOAT64_ELEMENTS",
        ElementsKindUint8Clamped = "ElementsKind::UINT8_CLAMPED_ELEMENTS",
        ElementsKindBigUint64 = "ElementsKind::BIGUINT64_ELEMENTS",
        ElementsKindBigInt64 = "ElementsKind::BIGINT64_ELEMENTS",
        ElementsKindFloat16 = "ElementsKind::FLOAT16_ELEMENTS",
        ElementsKindRabGsabUint8 = "ElementsKind::RAB_GSAB_UINT8_ELEMENTS",
        ElementsKindRabGsabInt8 = "ElementsKind::RAB_GSAB_INT8_ELEMENTS",
        ElementsKindRabGsabUint16 = "ElementsKind::RAB_GSAB_UINT16_ELEMENTS",
        ElementsKindRabGsabInt16 = "ElementsKind::RAB_GSAB_INT16_ELEMENTS",
        ElementsKindRabGsabUint32 = "ElementsKind::RAB_GSAB_UINT32_ELEMENTS",
        ElementsKindRabGsabInt32 = "ElementsKind::RAB_GSAB_INT32_ELEMENTS",
        ElementsKindRabGsabFloat32 = "ElementsKind::RAB_GSAB_FLOAT32_ELEMENTS",
        ElementsKindRabGsabFloat64 = "ElementsKind::RAB_GSAB_FLOAT64_ELEMENTS",
        ElementsKindRabGsabUint8Clamped = "ElementsKind::RAB_GSAB_UINT8_CLAMPED_ELEMENTS",
        ElementsKindRabGsabBigUint64 = "ElementsKind::RAB_GSAB_BIGUINT64_ELEMENTS",
        ElementsKindRabGsabBigInt64 = "ElementsKind::RAB_GSAB_BIGINT64_ELEMENTS",
        ElementsKindRabGsabFloat16 = "ElementsKind::RAB_GSAB_FLOAT16_ELEMENTS",

        /// 12.4 only; from 13.6 `kModuleWithTopLevelAwait`.
        FunctionKindArrowFunction = "FunctionKind::kArrowFunction",
        FunctionKindAsyncArrowFunction = "FunctionKind::kAsyncArrowFunction",
        FunctionKindAsyncFunction = "FunctionKind::kAsyncFunction",
        FunctionKindAsyncConciseMethod = "FunctionKind::kAsyncConciseMethod",
        FunctionKindStaticAsyncConciseMethod = "FunctionKind::kStaticAsyncConciseMethod",
        FunctionKindAsyncConciseGeneratorMethod = "FunctionKind::kAsyncConciseGeneratorMethod",
        FunctionKindStaticAsyncConciseGeneratorMethod =
            "FunctionKind::kStaticAsyncConciseGeneratorMethod",
        FunctionKindAsyncGeneratorFunction = "FunctionKind::kAsyncGeneratorFunction",
        FunctionKindGeneratorFunction = "FunctionKind::kGeneratorFunction",
        FunctionKindConciseGeneratorMethod = "FunctionKind::kConciseGeneratorMethod",
        FunctionKindStaticConciseGeneratorMethod = "FunctionKind::kStaticConciseGeneratorMethod",
        FunctionKindClassMembersInitializerFunction =
            "FunctionKind::kClassMembersInitializerFunction",

        /// From 14.6.
        FunctionKindClassMembersInitializerFunctionPrecededByStatic =
            "FunctionKind::kClassMembersInitializerFunctionPrecededByStatic",
        FunctionKindClassStaticInitializerFunction =
            "FunctionKind::kClassStaticInitializerFunction",

        /// From 14.6.
        FunctionKindClassStaticInitializerFunctionPrecededByMember =
            "FunctionKind::kClassStaticInitializerFunctionPrecededByMember",

        /// A promise's states (`v8-promise.h`).
        PromisePending = "Promise::kPending",
        PromiseFulfilled = "Promise::kFulfilled",
        PromiseRejected = "Promise::kRejected",

        /// The bits of the hole in a holey double array (`globals.h`): a
        /// NaN, as a 64-bit pattern.
        HoleNanInt64 = "internal::kHoleNanInt64",

        /// 1 where [`Field::JSDateValue`] holds the time as a raw `float64`,
        /// as from 13.6, and 0 where it holds a tagged number, as
        /// `class-debug-readers.cc` reads it.
        JSDateValueIsFloat64 = "JSDate::value is float64",

        /// An ordered hash table's slots (`ordered-hash-table.h`), in
        /// elements from its `FixedArray::Objects`: its counts, then its
        /// buckets from `HashTableStartIndex()`, each the first entry of its
        /// chain or `kNotFound`, then its entries of `kEntrySize`, each its
        /// key, a map's value at `kValueOffset`, and the next entry of its
        /// chain at `kChainOffset`. An obsolete table's deleted count is
        /// `kClearedTableSentinel` when it was cleared.
        OrderedHashMapEntrySize = "OrderedHashMap::kEntrySize",
        OrderedHashMapValueOffset = "OrderedHashMap::kValueOffset",
        OrderedHashMapNumberOfElementsIndex = "OrderedHashMap::NumberOfElementsIndex()",
        OrderedHashMapNumberOfDeletedElementsIndex =
            "OrderedHashMap::NumberOfDeletedElementsIndex()",
        OrderedHashMapNumberOfBucketsIndex = "OrderedHashMap::NumberOfBucketsIndex()",
        OrderedHashMapHashTableStartIndex = "OrderedHashMap::HashTableStartIndex()",
        OrderedHashSetEntrySize = "OrderedHashSet::kEntrySize",
        OrderedHashSetNumberOfElementsIndex = "OrderedHashSet::NumberOfElementsIndex()",
        OrderedHashSetNumberOfDeletedElementsIndex =
            "OrderedHashSet::NumberOfDeletedElementsIndex()",
        OrderedHashSetNumberOfBucketsIndex = "OrderedHashSet::NumberOfBucketsIndex()",
        OrderedHashSetHashTableStartIndex = "OrderedHashSet::HashTableStartIndex()",

        /// A number dictionary's entry's value and details, from its key
        /// at [`Constant::HashTableEntryKeyIndex`] (`dictionary.h`).
        NumberDictionaryEntryValueIndex = "NumberDictionary::kEntryValueIndex",
        NumberDictionaryEntryDetailsIndex = "NumberDictionary::kEntryDetailsIndex",

        /// A global dictionary's prefix: each of its entries,
        /// [`Constant::GlobalDictionaryShapeEntrySize`] long, is the
        /// `PropertyCell` at its key's index, which holds the property's
        /// name, value, and details.
        GlobalDictionaryShapePrefixSize = "GlobalDictionaryShape::kPrefixSize",

        /// Where a dictionary property's details keep its enumeration
        /// index (`property-details.h`).
        PropertyDetailsDictionaryStorageShift = "PropertyDetails::DictionaryStorageField::kShift",
        PropertyDetailsDictionaryStorageMask = "PropertyDetails::DictionaryStorageField::kMask",

        /// A context's slots, in elements from [`Field::ContextElements`]
        /// (`contexts.h`): its scope info, its previous context, and its
        /// extension, and how many slots come before its locals without and
        /// with an extension. Only a context whose scope info has
        /// `HasContextExtensionSlotBit` has an extension; a native context's
        /// extension is its global object. A context's native context is its
        /// map's [`Field::MapConstructorOrBackPointerOrNativeContext`].
        ContextScopeInfoIndex = "Context::SCOPE_INFO_INDEX",
        ContextPreviousIndex = "Context::PREVIOUS_INDEX",
        ContextExtensionIndex = "Context::EXTENSION_INDEX",
        ContextMinContextSlots = "Context::MIN_CONTEXT_SLOTS",
        ContextMinContextExtendedSlots = "Context::MIN_CONTEXT_EXTENDED_SLOTS",

        /// A native context's script context table and global proxy.
        ContextScriptContextTableIndex = "Context::SCRIPT_CONTEXT_TABLE_INDEX",
        ContextGlobalProxyIndex = "Context::GLOBAL_PROXY_INDEX",

        /// A native context's embedder data, an `EmbedderDataArray` whose
        /// slots Node fills (`node_context_data.h`).
        ContextEmbedderDataIndex = "Context::EMBEDDER_DATA_INDEX",

        /// A native context's `%Error%`, whose initial map's first
        /// descriptor is keyed by the private symbol every error keeps its
        /// stack under (`InstallError` in `bootstrapper.cc`).
        ContextErrorFunctionIndex = "Context::ERROR_FUNCTION_INDEX",

        /// What formatting an error's call sites compares with: a native
        /// context's `Promise.all`, `Promise.allSettled`, and `Promise.any`,
        /// which name an async frame by its promise's index; the `CallSite`
        /// constructor, whose prototype's `toString` writes a call site;
        /// and `%DataView%` and the initial `String.prototype`, whose
        /// builtins `Builtins::NameForStackTrace` names.
        ContextPromiseAllIndex = "Context::PROMISE_ALL_INDEX",
        ContextPromiseAllSettledIndex = "Context::PROMISE_ALL_SETTLED_INDEX",
        ContextPromiseAnyIndex = "Context::PROMISE_ANY_INDEX",
        ContextCallSiteFunctionIndex = "Context::CALLSITE_FUNCTION_INDEX",
        ContextDataViewFunctionIndex = "Context::DATA_VIEW_FUN_INDEX",
        ContextInitialStringPrototypeIndex = "Context::INITIAL_STRING_PROTOTYPE_INDEX",

        /// Where a JavaScript frame keeps its argument count, from its
        /// frame pointer (`frame-constants.h`): with its receiver, which
        /// [`Constant::JSArgcReceiverSlots`] counts.
        StandardFrameArgCOffset = "StandardFrameConstants::kArgCOffset",

        /// An unoptimized frame's slots from its frame pointer: its first
        /// register, where its arguments begin above its return address
        /// (`v8dbg_off_fp_args`), and its feedback vector.
        UnoptimizedFrameRegisterFileFromFp = "UnoptimizedFrameConstants::kRegisterFileFromFp",
        UnoptimizedFrameFirstParamFromFp = "UnoptimizedFrameConstants::kFirstParamFromFp",

        /// How many of a JavaScript call's argument count are its receiver
        /// (`globals.h`).
        JSArgcReceiverSlots = "internal::kJSArgcReceiverSlots",

        /// What an await chain is read from: the instance types of a
        /// promise reaction, a capability, and an async generator's
        /// request; the continuation of a generator that runs
        /// (`js-generator.h`); and the context slots of the closures
        /// `Promise.all`, `allSettled`, and `any` give each element, which
        /// hold the capability they settle, and of a capability's default
        /// resolve function, which holds its promise until it resolves
        /// (`builtins-promise.h`; `kPromiseSlot` through 13.6).
        PromiseReactionType = "PROMISE_REACTION_TYPE",
        PromiseCapabilityType = "PROMISE_CAPABILITY_TYPE",
        AsyncGeneratorRequestType = "ASYNC_GENERATOR_REQUEST_TYPE",
        GeneratorExecuting = "JSGeneratorObject::kGeneratorExecuting",
        PromiseAllResolveElementCapabilitySlot =
            "PromiseBuiltins::kPromiseAllResolveElementCapabilitySlot",
        PromiseAnyRejectElementCapabilitySlot =
            "PromiseBuiltins::kPromiseAnyRejectElementCapabilitySlot",
        PromiseIfNotResolvedSlot = "PromiseBuiltins::kPromiseIfNotResolvedSlot",

        /// What a thread's frames are read from while it runs: where an
        /// isolate keeps its `ThreadLocalTop`, the frame pointer and return
        /// address of the fast C call it makes (`v8-internal.h`'s
        /// `Internals`), whether its stack can be walked and whether it
        /// shares a heap with other isolates (`IsolateData`'s field list);
        /// how far V8's root register points
        /// past the isolate (`kRootRegisterBias`, `constants-x64.h`).
        IsolateThreadLocalTopOffset = "Internals::kIsolateThreadLocalTopOffset",
        IsolateFastCCallCallerFpOffset = "Internals::kIsolateFastCCallCallerFpOffset",
        IsolateFastCCallCallerPcOffset = "Internals::kIsolateFastCCallCallerPcOffset",
        IsolateStackIsIterableOffset = "IsolateData::kStackIsIterableOffset",
        IsolateUsesSharedHeapFlagOffset = "IsolateData::kUsesSharedHeapFlagOffset",
        IsolateRootBias = "IsolateData::kIsolateRootBias",

        /// `ThreadLocalTop`'s members (`thread-local-top.h`): the frame
        /// pointer of the innermost exit frame, the isolate it belongs to,
        /// the stack pointer of the outermost entry into JavaScript, and
        /// the VM state; with `StateTag::GC`, the state of a collection
        /// (`v8-unwinder.h`).
        ThreadLocalTopCEntryFp = "offsetof(ThreadLocalTop, c_entry_fp_)",
        ThreadLocalTopIsolate = "offsetof(ThreadLocalTop, isolate_)",
        ThreadLocalTopJsEntrySp = "offsetof(ThreadLocalTop, js_entry_sp_)",
        ThreadLocalTopCurrentVmState = "offsetof(ThreadLocalTop, current_vm_state_)",
        StateTagGc = "StateTag::GC",

        /// Where each item of the stack of entries an isolate keeps for
        /// the thread that entered it holds the isolate that thread had
        /// entered before, if any, and the item before it (`isolate.h`'s
        /// `Isolate::EntryStackItem`).
        EntryStackItemPreviousIsolate = "offsetof(Isolate::EntryStackItem, previous_isolate)",
        EntryStackItemPreviousItem = "offsetof(Isolate::EntryStackItem, previous_item)",

        /// Where every frame keeps its caller's frame pointer and return
        /// address, and its context or marker, from its frame pointer
        /// (`frame-constants.h`).
        CommonFrameCallerFpOffset = "CommonFrameConstants::kCallerFPOffset",
        CommonFrameCallerPcOffset = "CommonFrameConstants::kCallerPCOffset",
        CommonFrameContextOrFrameTypeOffset = "CommonFrameConstants::kContextOrFrameTypeOffset",

        /// Where x64's entry frame keeps the exit frame pointer, and from
        /// 13.6 the fast C call's frame pointer and return address, that
        /// it cleared on entering JavaScript (`frame-constants-x64.h`,
        /// without Windows' branch).
        EntryFrameNextExitFrameFpOffset = "EntryFrameConstants::kNextExitFrameFPOffset",
        EntryFrameNextFastCallFrameFpOffset = "EntryFrameConstants::kNextFastCallFrameFPOffset",
        EntryFrameNextFastCallFramePcOffset = "EntryFrameConstants::kNextFastCallFramePCOffset",
    }
}

impl Constant {
    #[must_use]
    pub fn is_torque(self) -> bool {
        let name = self.name();
        name.ends_with("_TYPE") || name.contains("::") || name.contains('(')
    }
}
