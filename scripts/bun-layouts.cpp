// Extracts JavaScriptCore and Bun SourceProvider struct offsets and constants
// for microscope-lang-bun. Compiled by scripts/bun-layouts.sh against each
// pinned Bun version's WebKit + Bun headers.

#include <algorithm>
#include <array>
#include <atomic>
#include <bit>
#include <cstddef>
#include <cstdint>
#include <cstdio>
#include <functional>
#include <limits>
#include <memory>
#include <new>
#include <optional>
#include <ranges>
#include <span>
#include <string>
#include <string_view>
#include <tuple>
#include <type_traits>
#include <utility>
#include <variant>
#include <vector>

#include "cmakeconfig.h"

#ifndef BUILDING_JSCONLY__
#define BUILDING_JSCONLY__ 1
#endif
#ifndef BUILDING_WITH_CMAKE
#define BUILDING_WITH_CMAKE 1
#endif
#ifndef HAVE_CONFIG_H
#define HAVE_CONFIG_H 1
#endif

// Expose private/protected members so offsetof works on JSC classes without
// patching WebKit headers.
#define private public
#define protected public

#include <JavaScriptCore/BaselineJITCode.h>
#include <JavaScriptCore/CachedTypes.h>
#include <JavaScriptCore/CallFrame.h>
#include <JavaScriptCore/CodeBlock.h>
#include <JavaScriptCore/CodeOrigin.h>
#include <JavaScriptCore/DFGCodeOriginPool.h>
#include <JavaScriptCore/ExpressionInfo.h>
#include <JavaScriptCore/FunctionExecutable.h>
#include <JavaScriptCore/FunctionRareData.h>
#include <JavaScriptCore/InlineCallFrame.h>
#include <JavaScriptCore/InstructionStream.h>
#include <JavaScriptCore/JITCode.h>
#include <JavaScriptCore/JSFunction.h>
#include <JavaScriptCore/JSType.h>
#include <JavaScriptCore/PCToCodeOriginMap.h>
#include <JavaScriptCore/ScriptExecutable.h>
#include <JavaScriptCore/SourceCode.h>
#include <JavaScriptCore/SourceProvider.h>
#include <JavaScriptCore/UnlinkedCodeBlock.h>
#include <JavaScriptCore/UnlinkedFunctionExecutable.h>
#include <wtf/text/StringImpl.h>

#if ENABLE(DFG_JIT)
#include "DFGCommonData.h"
#include "DFGJITCode.h"
#endif
#if ENABLE(FTL_JIT)
#include "FTLJITCode.h"
#endif

#include "ZigSourceProvider.h"

#undef private
#undef protected

template <typename T>
static size_t field_offset(const void* base, const T* member) {
    return static_cast<size_t>(
        reinterpret_cast<const char*>(member) - reinterpret_cast<const char*>(base)
    );
}

#define OFF(Type, Member) \
    field_offset(reinterpret_cast<const Type*>(0x1000), &(reinterpret_cast<const Type*>(0x1000)->Member))

static void emit_field(const char* name, size_t value) {
    std::printf("            (Field::%s, %zu),\n", name, value);
}

static void emit_const(const char* name, uint64_t value) {
    std::printf("            (Constant::%s, %llu),\n", name, static_cast<unsigned long long>(value));
}

int main(int argc, char** argv) {
    if (argc < 4) {
        std::fprintf(stderr, "usage: %s <version> <webkit_commit> <arch>\n", argv[0]);
        return 1;
    }
    const char* version = argv[1];
    const char* commit = argv[2];
    const char* arch = argv[3];

    std::printf("    Generated {\n");
    std::printf("        version: \"%s\",\n", version);
    std::printf("        webkit_commit: \"%s\",\n", commit);
    std::printf("        arch: Arch::%s,\n", arch);
    std::printf("        fields: &[\n");

    // CallFrame stack slots relative to frame pointer.
    emit_field("CallFrameCodeBlock", static_cast<size_t>(JSC::CallFrameSlot::codeBlock) * sizeof(uint64_t));
    emit_field("CallFrameCallee", static_cast<size_t>(JSC::CallFrameSlot::callee) * sizeof(uint64_t));
    emit_field("CallFrameArgumentCount", static_cast<size_t>(JSC::CallFrameSlot::argumentCountIncludingThis) * sizeof(uint64_t));
    emit_field("CallFrameCallSiteIndex", static_cast<size_t>(JSC::CallFrameSlot::argumentCountIncludingThis) * sizeof(uint64_t) + 4);

    // JSCell / JSFunction / FunctionRareData.
    emit_field("JSCellType", static_cast<size_t>(JSC::JSCell::typeInfoTypeOffset()));
    emit_field("JSFunctionExecutableOrRareData", static_cast<size_t>(JSC::JSFunction::offsetOfExecutableOrRareData()));
    emit_field("FunctionRareDataExecutable", static_cast<size_t>(JSC::FunctionRareData::offsetOfExecutable()));

    // ScriptExecutable / FunctionExecutable / UnlinkedFunctionExecutable.
    emit_field("ScriptExecutableSourceProvider", OFF(JSC::ScriptExecutable, m_source.m_provider));
    emit_field("ScriptExecutableSourceStartOffset", OFF(JSC::ScriptExecutable, m_source.m_startOffset));
    emit_field("FunctionExecutableUnlinked", OFF(JSC::FunctionExecutable, m_unlinkedExecutable));
    emit_field("UnlinkedFunctionExecutableEcmaName", OFF(JSC::UnlinkedFunctionExecutable, m_ecmaName));
    emit_field("UnlinkedFunctionExecutableNameIsDeferred", OFF(JSC::UnlinkedFunctionExecutable, m_nameIsDeferred));
    emit_field("UnlinkedFunctionExecutableMembersAreDeferred", OFF(JSC::UnlinkedFunctionExecutable, m_membersAreDeferred));
    emit_field("UnlinkedFunctionExecutablePendingDecoder", OFF(JSC::UnlinkedFunctionExecutable, m_members.m_pending.decoder));
    emit_field("UnlinkedFunctionExecutablePendingRecord", OFF(JSC::UnlinkedFunctionExecutable, m_members.m_pending.record));

    // Bytecode cache Decoder & DecoderStringTable.
    emit_field("DecoderPayload", OFF(JSC::Decoder, m_payload));
    emit_field("DecoderPayloadSize", OFF(JSC::Decoder, m_payloadSize));
    emit_field("DecoderExternalStrings", OFF(JSC::Decoder, m_externalStrings));
    emit_field("DecoderStringTableBytes", OFF(JSC::DecoderStringTable, m_bytes));
    emit_field("DecoderStringTableCount", OFF(JSC::DecoderStringTable, m_count));

    // CodeBlock & UnlinkedCodeBlock.
    emit_field("CodeBlockUnlinkedCode", OFF(JSC::CodeBlock, m_unlinkedCode));
    emit_field("CodeBlockOwnerExecutable", OFF(JSC::CodeBlock, m_ownerExecutable));
    emit_field("CodeBlockJitCode", static_cast<size_t>(JSC::CodeBlock::jitCodeOffset()));
    emit_field("UnlinkedCodeBlockInstructions", OFF(JSC::UnlinkedCodeBlock, m_instructions));
    emit_field("UnlinkedCodeBlockExpressionInfo", OFF(JSC::UnlinkedCodeBlock, m_expressionInfo));
    emit_field("UnlinkedCodeBlockCachedExpressionInfo", OFF(JSC::UnlinkedCodeBlock, m_cachedExpressionInfo));
    emit_field("InstructionStreamBytes", OFF(JSC::JSInstructionStream, m_bytes));

    // Compute m_codeType byte offset and shift inside UnlinkedCodeBlock by writing
    // a sentinel value to a zeroed buffer.
    {
        alignas(JSC::UnlinkedCodeBlock) unsigned char buf[sizeof(JSC::UnlinkedCodeBlock)] = {};
        auto* ucb = reinterpret_cast<JSC::UnlinkedCodeBlock*>(buf);
        ucb->m_codeType = 3;
        size_t byte_off = 0;
        uint8_t mask = 0;
        for (size_t i = 0; i < sizeof(buf); ++i) {
            if (buf[i] != 0) {
                byte_off = i;
                mask = buf[i];
                break;
            }
        }
        emit_field("UnlinkedCodeBlockCodeTypeByte", byte_off);
        emit_field("UnlinkedCodeBlockCodeTypeMask", mask);
    }

    // JITCode & Baseline / DFG / FTL layouts.
    emit_field("JitCodeJitType", static_cast<size_t>(JSC::JITCode::offsetOfJITType()));
    emit_field("BaselineJitCodePcMap", OFF(JSC::BaselineJITCode, m_pcToCodeOriginMap));
    emit_field("DfgJitCodeCommon", static_cast<size_t>(JSC::DFG::JITCode::commonDataOffset()));
    emit_field("FtlJitCodeCommon", static_cast<size_t>(JSC::FTL::JITCode::commonDataOffset()));
    emit_field("DfgCommonCodeOrigins", OFF(JSC::DFG::CommonData, codeOrigins));
    emit_field("DfgCommonPcMap", OFF(JSC::DFG::CommonData, m_pcToCodeOriginMap));
    emit_field("CodeOriginPoolBuffer", OFF(JSC::DFG::CodeOriginPool, m_codeOrigins.m_buffer));
    emit_field("CodeOriginPoolSize", OFF(JSC::DFG::CodeOriginPool, m_codeOrigins.m_size));

    // InlineCallFrame.
    emit_field("InlineCallFrameBaselineCodeBlock", OFF(JSC::InlineCallFrame, baselineCodeBlock));
    emit_field("InlineCallFrameDirectCaller", OFF(JSC::InlineCallFrame, directCaller));

    // PCToCodeOriginMap.
    emit_field("PcMapCompressedPcSize", OFF(JSC::PCToCodeOriginMap, m_compressedPCBufferSize));
    emit_field("PcMapCompressedOriginsSize", OFF(JSC::PCToCodeOriginMap, m_compressedCodeOriginsSize));
    emit_field("PcMapCompressedPcs", OFF(JSC::PCToCodeOriginMap, m_compressedPCs));
    emit_field("PcMapCompressedOrigins", OFF(JSC::PCToCodeOriginMap, m_compressedCodeOrigins));
    emit_field("PcMapRangeStart", OFF(JSC::PCToCodeOriginMap, m_pcRangeStart));
    emit_field("PcMapRangeEnd", OFF(JSC::PCToCodeOriginMap, m_pcRangeEnd));

    // ExpressionInfo.
    emit_field("ExpressionInfoChapters", OFF(JSC::ExpressionInfo, m_numberOfChapters));
    emit_field("ExpressionInfoEncoded", OFF(JSC::ExpressionInfo, m_numberOfEncodedInfo));
    emit_field("ExpressionInfoExtensions", OFF(JSC::ExpressionInfo, m_numberOfEncodedInfoExtensions));
    emit_field("ExpressionInfoBorrowedPayload", OFF(JSC::ExpressionInfo, m_borrowedPayload));
    emit_field("ExpressionInfoSize", sizeof(JSC::ExpressionInfo));

    // SourceProvider, StringSourceProvider, Zig::SourceProvider, StringImpl.
    emit_field("SourceProviderOriginUrl", OFF(JSC::SourceProvider, m_sourceOrigin.m_url.m_string));
    emit_field("SourceProviderUrl", OFF(JSC::SourceProvider, m_sourceURL));
    emit_field("SourceProviderStartLine", OFF(JSC::SourceProvider, m_startPosition.m_line));
    emit_field("SourceProviderStartColumn", OFF(JSC::SourceProvider, m_startPosition.m_column));
    emit_field("StringSourceProviderSource", OFF(JSC::StringSourceProvider, m_source));
    emit_field("ZigSourceProviderBunVm", OFF(Zig::SourceProvider, m_bunVM));
    emit_field("ZigSourceProviderSource", OFF(Zig::SourceProvider, m_source));
    emit_field("StringImplLength", static_cast<size_t>(WTF::StringImpl::lengthMemoryOffset()));
    emit_field("StringImplData", static_cast<size_t>(WTF::StringImpl::dataOffset()));
    emit_field("StringImplHashAndFlags", static_cast<size_t>(WTF::StringImpl::flagsOffset()));

    std::printf("        ],\n");
    std::printf("        constants: &[\n");

    emit_const("JSFunctionType", static_cast<uint64_t>(JSC::JSFunctionType));
    emit_const("InternalFunctionType", static_cast<uint64_t>(JSC::InternalFunctionType));
    emit_const("FunctionExecutableType", static_cast<uint64_t>(JSC::FunctionExecutableType));
    emit_const("ModuleProgramExecutableType", static_cast<uint64_t>(JSC::ModuleProgramExecutableType));
    emit_const("ProgramExecutableType", static_cast<uint64_t>(JSC::ProgramExecutableType));
    emit_const("EvalExecutableType", static_cast<uint64_t>(JSC::EvalExecutableType));
    emit_const("JSFunctionRareDataTag", static_cast<uint64_t>(JSC::JSFunction::rareDataTag));
    emit_const("JitTypeInterpreterThunk", static_cast<uint64_t>(JSC::JITType::InterpreterThunk));
    emit_const("JitTypeBaseline", static_cast<uint64_t>(JSC::JITType::BaselineJIT));
    emit_const("JitTypeDfg", static_cast<uint64_t>(JSC::JITType::DFGJIT));
    emit_const("JitTypeFtl", static_cast<uint64_t>(JSC::JITType::FTLJIT));
    emit_const("CodeTypeGlobal", static_cast<uint64_t>(JSC::GlobalCode));
    emit_const("CodeTypeEval", static_cast<uint64_t>(JSC::EvalCode));
    emit_const("CodeTypeFunction", static_cast<uint64_t>(JSC::FunctionCode));
    emit_const("CodeTypeModule", static_cast<uint64_t>(JSC::ModuleCode));
    emit_const("StringImplFlag8Bit", static_cast<uint64_t>(WTF::StringImpl::flagIs8Bit()));
    emit_const("EffectiveAddressWidth", static_cast<uint64_t>(OS_CONSTANT(EFFECTIVE_ADDRESS_WIDTH)));
    emit_const("CachedFunctionExecutableMetadataSize", static_cast<uint64_t>(sizeof(JSC::CachedFunctionExecutableMetadata)));

    std::printf("        ],\n");
    std::printf("    },\n");
    return 0;
}
