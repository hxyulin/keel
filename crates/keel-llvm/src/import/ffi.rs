//! Private LLVM C API boundary. Handles stay inside an import session.
use std::{
    ffi::{CStr, CString, c_char, c_void},
    path::Path,
};
type Raw = *mut c_void;
pub(super) type Ref = usize;

// Each entry pairs its symbol with an ABI signature or a handle wrapper.
// Declaration order determines which missing symbol is reported first.
macro_rules! llvm_api {
    ($($name:ident = $symbol:literal $signature:tt;)+) => {
        pub(super) struct Api {
            $($name: llvm_api!(@signature $signature),)+
            _library: libloading::Library,
        }

        impl Api {
            pub(super) fn load(path: &Path) -> Result<Self, String> {
                // SAFETY: the caller supplies a trusted LLVM library.
                let library = unsafe { libloading::Library::new(path) }
                    .map_err(|e| e.to_string())?;
                let api = Self {
                    // SAFETY: each LLVM symbol uses its declared C signature.
                    // The library stays loaded for as long as the pointers can be used.
                    $($name: unsafe {
                        *library.get($symbol.to_bytes_with_nul()).map_err(|e| e.to_string())?
                    },)+
                    _library: library,
                };
                let mut version = [0; 3];
                // SAFETY: all version outputs point to valid writable u32 values.
                unsafe {
                    (api.get_version)(&mut version[0], &mut version[1], &mut version[2]);
                }
                if version[0] != 23 {
                    return Err(format!("validated LLVM major is 23; loaded {version:?}"));
                }
                Ok(api)
            }

            $(llvm_api!(@wrapper $name $signature);)+
        }
    };
    (@signature [raw($($arg:ty),*) $(-> $ret:ty)?]) => {
        unsafe extern "C" fn($($arg),*) $(-> $ret)?
    };
    (@signature [($($arg:ident: $ty:ident),+) -> $ret:ident]) => {
        unsafe extern "C" fn($(llvm_api!(@raw_type $ty)),+) -> llvm_api!(@raw_type $ret)
    };
    (@wrapper $name:ident [raw $($signature:tt)*]) => {};
    (@wrapper $name:ident [($($arg:ident: $ty:ident),+) -> $ret:ident]) => {
        pub(super) fn $name(&self, $($arg: $ty),+) -> $ret {
            // SAFETY: importer call sites supply handles from the live LLVM session
            // and uphold each operation's preconditions, such as valid indices.
            let result = unsafe { (self.$name)($(llvm_api!(@argument $ty, $arg)),+) };
            llvm_api!(@result $ret, result)
        }
    };
    (@raw_type Ref) => { Raw };
    (@raw_type bool) => { i32 };
    (@raw_type $ty:ident) => { $ty };
    (@argument Ref, $arg:ident) => { $arg as Raw };
    (@argument $ty:ident, $arg:ident) => { $arg };
    (@result Ref, $result:ident) => { $result as Ref };
    (@result bool, $result:ident) => { $result != 0 };
    (@result $ty:ident, $result:ident) => { $result };
}

llvm_api! {
    get_version = c"LLVMGetVersion" [raw(*mut u32, *mut u32, *mut u32)];
    context_create = c"LLVMContextCreate" [raw() -> Raw];
    context_dispose = c"LLVMContextDispose" [raw(Raw)];
    create_memory_buffer_with_memory_range_copy = c"LLVMCreateMemoryBufferWithMemoryRangeCopy"
        [raw(*const c_char, usize, *const c_char) -> Raw];
    parse_ir_in_context = c"LLVMParseIRInContext" [raw(Raw, Raw, *mut Raw, *mut Raw) -> i32];
    verify_module = c"LLVMVerifyModule" [raw(Raw, i32, *mut Raw) -> i32];
    dispose_message = c"LLVMDisposeMessage" [raw(Raw)];
    dispose_module = c"LLVMDisposeModule" [raw(Raw)];
    get_target = c"LLVMGetTarget" [raw(Raw) -> *const c_char];
    get_data_layout_str = c"LLVMGetDataLayoutStr" [raw(Raw) -> *const c_char];
    get_module_inline_asm = c"LLVMGetModuleInlineAsm" [raw(Raw, *mut usize) -> Raw];
    get_first_function = c"LLVMGetFirstFunction" [(module: Ref) -> Ref];
    get_next_function = c"LLVMGetNextFunction" [(function: Ref) -> Ref];
    get_first_global = c"LLVMGetFirstGlobal" [(module: Ref) -> Ref];
    get_first_global_alias = c"LLVMGetFirstGlobalAlias" [(module: Ref) -> Ref];
    get_first_global_i_func = c"LLVMGetFirstGlobalIFunc" [(module: Ref) -> Ref];
    get_value_name2 = c"LLVMGetValueName2" [raw(Raw, *mut usize) -> Raw];
    get_named_metadata = c"LLVMGetNamedMetadata" [raw(Raw, *const c_char, usize) -> Raw];
    get_md_kind_id_in_context = c"LLVMGetMDKindIDInContext" [raw(Raw, *const c_char, u32) -> u32];
    get_metadata = c"LLVMGetMetadata" [raw(Raw, u32) -> Raw];
    get_md_node_num_operands = c"LLVMGetMDNodeNumOperands" [raw(Raw) -> u32];
    get_md_node_operands = c"LLVMGetMDNodeOperands" [raw(Raw, *mut Raw)];
    print_value_to_string = c"LLVMPrintValueToString" [raw(Raw) -> Raw];
    global_get_value_type = c"LLVMGlobalGetValueType" [(value: Ref) -> Ref];
    type_of = c"LLVMTypeOf" [(value: Ref) -> Ref];
    get_type_kind = c"LLVMGetTypeKind" [(value: Ref) -> u32];
    get_int_type_width = c"LLVMGetIntTypeWidth" [(value: Ref) -> u32];
    get_type_context = c"LLVMGetTypeContext" [(ty: Ref) -> Ref];
    int_type_in_context = c"LLVMIntTypeInContext" [(context: Ref, bits: u32) -> Ref];
    is_a_constant_fp = c"LLVMIsAConstantFP" [(value: Ref) -> Ref];
    is_undef = c"LLVMIsUndef" [(value: Ref) -> bool];
    is_poison = c"LLVMIsPoison" [(value: Ref) -> bool];
    is_a_insert_value_inst = c"LLVMIsAInsertValueInst" [(value: Ref) -> Ref];
    const_bit_cast = c"LLVMConstBitCast" [(value: Ref, ty: Ref) -> Ref];
    get_f_cmp_predicate = c"LLVMGetFCmpPredicate" [(value: Ref) -> u32];
    get_fast_math_flags = c"LLVMGetFastMathFlags" [(value: Ref) -> u32];
    can_value_use_fast_math_flags = c"LLVMCanValueUseFastMathFlags" [(value: Ref) -> i32];
    get_pointer_address_space = c"LLVMGetPointerAddressSpace" [(value: Ref) -> u32];
    get_return_type = c"LLVMGetReturnType" [(function_type: Ref) -> Ref];
    is_function_var_arg = c"LLVMIsFunctionVarArg" [(value: Ref) -> i32];
    get_function_call_conv = c"LLVMGetFunctionCallConv" [(value: Ref) -> u32];
    get_instruction_call_conv = c"LLVMGetInstructionCallConv" [(value: Ref) -> u32];
    get_linkage = c"LLVMGetLinkage" [(value: Ref) -> u32];
    get_visibility = c"LLVMGetVisibility" [(value: Ref) -> u32];
    has_personality_fn = c"LLVMHasPersonalityFn" [(value: Ref) -> i32];
    get_personality_fn = c"LLVMGetPersonalityFn" [(value: Ref) -> Ref];
    get_first_use = c"LLVMGetFirstUse" [(value: Ref) -> Ref];
    get_next_use = c"LLVMGetNextUse" [(value: Ref) -> Ref];
    get_user = c"LLVMGetUser" [(value: Ref) -> Ref];
    get_num_clauses = c"LLVMGetNumClauses" [(value: Ref) -> u32];
    get_clause = c"LLVMGetClause" [(landing_pad: Ref, index: u32) -> Ref];
    is_cleanup = c"LLVMIsCleanup" [(value: Ref) -> i32];
    get_num_indices = c"LLVMGetNumIndices" [(value: Ref) -> u32];
    get_indices = c"LLVMGetIndices" [raw(Raw) -> *mut u32];
    get_gc = c"LLVMGetGC" [raw(Raw) -> *const c_char];
    get_section = c"LLVMGetSection" [raw(Raw) -> *const c_char];
    get_comdat = c"LLVMGetComdat" [(value: Ref) -> Ref];
    has_prefix_data = c"LLVMHasPrefixData" [(value: Ref) -> i32];
    has_prologue_data = c"LLVMHasPrologueData" [(value: Ref) -> i32];
    get_dll_storage_class = c"LLVMGetDLLStorageClass" [(value: Ref) -> u32];
    get_num_operand_bundles = c"LLVMGetNumOperandBundles" [(value: Ref) -> u32];
    get_alignment = c"LLVMGetAlignment" [(value: Ref) -> u32];
    count_params = c"LLVMCountParams" [(value: Ref) -> u32];
    get_param = c"LLVMGetParam" [(function: Ref, index: u32) -> Ref];
    get_enum_attribute_kind_for_name = c"LLVMGetEnumAttributeKindForName"
        [raw(*const c_char, usize) -> u32];
    get_enum_attribute_at_index = c"LLVMGetEnumAttributeAtIndex"
        [(function: Ref, index: u32, kind: u32) -> Ref];
    get_call_site_enum_attribute = c"LLVMGetCallSiteEnumAttribute"
        [(call: Ref, index: u32, kind: u32) -> Ref];
    get_attribute_count_at_index = c"LLVMGetAttributeCountAtIndex" [(function: Ref, index: u32) -> u32];
    get_attributes_at_index = c"LLVMGetAttributesAtIndex" [raw(Raw, u32, *mut Raw)];
    get_call_site_attribute_count = c"LLVMGetCallSiteAttributeCount" [(call: Ref, index: u32) -> u32];
    get_call_site_attributes = c"LLVMGetCallSiteAttributes" [raw(Raw, u32, *mut Raw)];
    is_string_attribute = c"LLVMIsStringAttribute" [(value: Ref) -> i32];
    get_enum_attribute_value = c"LLVMGetEnumAttributeValue" [raw(Raw) -> u64];
    get_enum_attribute_kind = c"LLVMGetEnumAttributeKind" [(value: Ref) -> u32];
    get_type_attribute_value = c"LLVMGetTypeAttributeValue" [(value: Ref) -> Ref];
    count_param_types = c"LLVMCountParamTypes" [(value: Ref) -> u32];
    get_param_types = c"LLVMGetParamTypes" [raw(Raw, *mut Raw)];
    is_packed_struct = c"LLVMIsPackedStruct" [(value: Ref) -> i32];
    get_string_attribute_kind = c"LLVMGetStringAttributeKind" [raw(Raw, *mut u32) -> Raw];
    get_first_basic_block = c"LLVMGetFirstBasicBlock" [(function: Ref) -> Ref];
    get_next_basic_block = c"LLVMGetNextBasicBlock" [(block: Ref) -> Ref];
    get_first_instruction = c"LLVMGetFirstInstruction" [(block: Ref) -> Ref];
    get_next_instruction = c"LLVMGetNextInstruction" [(instruction: Ref) -> Ref];
    get_instruction_opcode = c"LLVMGetInstructionOpcode" [(value: Ref) -> u32];
    get_num_operands = c"LLVMGetNumOperands" [(value: Ref) -> i32];
    get_operand = c"LLVMGetOperand" [(value: Ref, index: u32) -> Ref];
    is_a_constant_int = c"LLVMIsAConstantInt" [(value: Ref) -> Ref];
    is_a_constant_pointer_null = c"LLVMIsAConstantPointerNull" [(value: Ref) -> Ref];
    is_a_function = c"LLVMIsAFunction" [(value: Ref) -> Ref];
    is_a_instruction = c"LLVMIsAInstruction" [(value: Ref) -> Ref];
    const_int_get_z_ext_value = c"LLVMConstIntGetZExtValue" [(constant: Ref) -> u64];
    const_int_get_s_ext_value = c"LLVMConstIntGetSExtValue" [(constant: Ref) -> i64];
    get_i_cmp_predicate = c"LLVMGetICmpPredicate" [(value: Ref) -> u32];
    get_called_value = c"LLVMGetCalledValue" [(value: Ref) -> Ref];
    get_called_function_type = c"LLVMGetCalledFunctionType" [(value: Ref) -> Ref];
    get_tail_call_kind = c"LLVMGetTailCallKind" [(value: Ref) -> u32];
    get_num_arg_operands = c"LLVMGetNumArgOperands" [(value: Ref) -> u32];
    get_volatile = c"LLVMGetVolatile" [(value: Ref) -> i32];
    get_ordering = c"LLVMGetOrdering" [(value: Ref) -> u32];
    _get_nuw = c"LLVMGetNUW" [raw(Raw) -> i32];
    _get_nsw = c"LLVMGetNSW" [raw(Raw) -> i32];
    _get_exact = c"LLVMGetExact" [raw(Raw) -> i32];
    create_target_data = c"LLVMCreateTargetData" [raw(*const c_char) -> Raw];
    dispose_target_data = c"LLVMDisposeTargetData" [raw(Raw)];
    byte_order = c"LLVMByteOrder" [(value: Ref) -> u32];
    pointer_size = c"LLVMPointerSize" [(value: Ref) -> u32];
    count_incoming = c"LLVMCountIncoming" [(value: Ref) -> u32];
    get_incoming_value = c"LLVMGetIncomingValue" [(phi: Ref, index: u32) -> Ref];
    get_incoming_block = c"LLVMGetIncomingBlock" [(phi: Ref, index: u32) -> Ref];
    get_num_successors = c"LLVMGetNumSuccessors" [(value: Ref) -> u32];
    get_successor = c"LLVMGetSuccessor" [(terminator: Ref, index: u32) -> Ref];
    get_condition = c"LLVMGetCondition" [(value: Ref) -> Ref];
    get_switch_case_value = c"LLVMGetSwitchCaseValue" [(switch: Ref, index: u32) -> Ref];
    get_gep_source_element_type = c"LLVMGetGEPSourceElementType" [(value: Ref) -> Ref];
    get_allocated_type = c"LLVMGetAllocatedType" [(value: Ref) -> Ref];
    get_element_type = c"LLVMGetElementType" [(value: Ref) -> Ref];
    get_array_length2 = c"LLVMGetArrayLength2" [(value: Ref) -> u64];
    is_opaque_struct = c"LLVMIsOpaqueStruct" [(value: Ref) -> i32];
    count_struct_element_types = c"LLVMCountStructElementTypes" [(value: Ref) -> u32];
    struct_get_type_at_index = c"LLVMStructGetTypeAtIndex" [(ty: Ref, index: u32) -> Ref];
    abi_size_of_type = c"LLVMABISizeOfType" [(layout: Ref, ty: Ref) -> u64];
    abi_alignment_of_type = c"LLVMABIAlignmentOfType" [(layout: Ref, ty: Ref) -> u32];
    offset_of_element = c"LLVMOffsetOfElement" [(layout: Ref, ty: Ref, index: u32) -> u64];
    get_next_global = c"LLVMGetNextGlobal" [(global: Ref) -> Ref];
    get_initializer = c"LLVMGetInitializer" [(value: Ref) -> Ref];
    is_global_constant = c"LLVMIsGlobalConstant" [(value: Ref) -> i32];
    is_thread_local = c"LLVMIsThreadLocal" [(value: Ref) -> i32];
    is_externally_initialized = c"LLVMIsExternallyInitialized" [(value: Ref) -> i32];
    is_a_constant_aggregate_zero = c"LLVMIsAConstantAggregateZero" [(value: Ref) -> Ref];
    is_a_constant_expr = c"LLVMIsAConstantExpr" [(value: Ref) -> Ref];
    get_const_opcode = c"LLVMGetConstOpcode" [(value: Ref) -> u32];
    get_aggregate_element = c"LLVMGetAggregateElement" [(value: Ref, index: u32) -> Ref];
    is_a_call_inst = c"LLVMIsACallInst" [(value: Ref) -> Ref];
    is_a_constant = c"LLVMIsAConstant" [(value: Ref) -> Ref];
    is_a_global_variable = c"LLVMIsAGlobalVariable" [(value: Ref) -> Ref];
}

impl Api {
    pub(super) fn get_enum_attribute_value(&self, attribute: Ref) -> u64 {
        // SAFETY: attribute was returned by LLVM's enum attribute lookup for the live module.
        unsafe { (self.get_enum_attribute_value)(attribute as Raw) }
    }
    pub(super) fn kind(&self, name: &str) -> u32 {
        // SAFETY: the string is readable for its supplied length.
        unsafe { (self.get_enum_attribute_kind_for_name)(name.as_ptr().cast(), name.len()) }
    }
    pub(super) fn name(&self, value: Ref) -> String {
        let mut len = 0;
        // SAFETY: value belongs to the live module; LLVM returns len readable bytes.
        unsafe {
            let ptr = (self.get_value_name2)(value as Raw, &mut len);
            if len == 0 {
                return String::new();
            }
            String::from_utf8_lossy(std::slice::from_raw_parts(ptr.cast(), len)).into_owned()
        }
    }
    pub(super) fn printed(&self, value: Ref) -> String {
        // SAFETY: LLVM returns an owned NUL-terminated message for a live value.
        unsafe {
            let ptr = (self.print_value_to_string)(value as Raw);
            let text = CStr::from_ptr(ptr.cast()).to_string_lossy().into_owned();
            (self.dispose_message)(ptr);
            text
        }
    }
    pub(super) fn attributes(&self, value: Ref, index: u32, call: bool) -> Vec<Ref> {
        let count = if call {
            self.get_call_site_attribute_count(value, index)
        } else {
            self.get_attribute_count_at_index(value, index)
        };
        let mut attrs = vec![0; count as usize];
        // SAFETY: buffer has LLVM's reported attribute count; Ref has pointer size/alignment.
        unsafe {
            let get = if call {
                self.get_call_site_attributes
            } else {
                self.get_attributes_at_index
            };
            get(value as Raw, index, attrs.as_mut_ptr().cast());
        }
        attrs
    }
    pub(super) fn params(&self, fty: Ref) -> Vec<Ref> {
        let mut params = vec![0; self.count_param_types(fty) as usize];
        // SAFETY: buffer has exactly LLVM's reported parameter count.
        unsafe {
            (self.get_param_types)(fty as Raw, params.as_mut_ptr().cast());
        }
        params
    }
    pub(super) fn indices(&self, inst: Ref) -> Vec<u32> {
        let count = self.get_num_indices(inst) as usize;
        if count == 0 {
            return Vec::new();
        }
        // SAFETY: LLVM owns count indices in the live verified instruction.
        unsafe { std::slice::from_raw_parts((self.get_indices)(inst as Raw), count).to_vec() }
    }
    pub(super) fn string_attribute(&self, attr: Ref) -> String {
        let mut len = 0;
        // SAFETY: LLVM returns len readable bytes for a string attribute.
        unsafe {
            let ptr = (self.get_string_attribute_kind)(attr as Raw, &mut len);
            if len == 0 {
                return String::new();
            }
            String::from_utf8_lossy(std::slice::from_raw_parts(ptr.cast(), len as usize))
                .into_owned()
        }
    }
    pub(super) fn attribute(&self, value: Ref, index: u32, name: &str, call: bool) -> Ref {
        let kind = self.kind(name);
        if call {
            self.get_call_site_enum_attribute(value, index, kind)
        } else {
            self.get_enum_attribute_at_index(value, index, kind)
        }
    }
    /// Read a verifier-checked metadata node on an instruction in this session.
    pub(super) fn metadata(&self, inst: Ref, name: &str) -> Option<Vec<Ref>> {
        let context = self.get_type_context(self.type_of(inst));
        // SAFETY: inst/context belong to the verified live module; LLVM does not
        // retain name. Recognized metadata kinds are verifier-checked MDNodes.
        unsafe {
            let kind = (self.get_md_kind_id_in_context)(
                context as Raw,
                name.as_ptr().cast(),
                name.len() as u32,
            );
            let node = (self.get_metadata)(inst as Raw, kind);
            if node.is_null() {
                return None;
            }
            let count = (self.get_md_node_num_operands)(node) as usize;
            let mut operands = vec![std::ptr::null_mut(); count];
            (self.get_md_node_operands)(node, operands.as_mut_ptr());
            Some(operands.into_iter().map(|value| value as Ref).collect())
        }
    }
    pub(super) fn text_property(&self, value: Ref, name: &str) -> String {
        let get = match name {
            "target" => self.get_target,
            "layout" => self.get_data_layout_str,
            "gc" => self.get_gc,
            _ => self.get_section,
        };
        // SAFETY: LLVM returns a borrowed NUL-terminated property or null.
        unsafe {
            let ptr = get(value as Raw);
            if ptr.is_null() {
                String::new()
            } else {
                CStr::from_ptr(ptr).to_string_lossy().into_owned()
            }
        }
    }
    pub(super) fn has_inline_asm(&self, module: Ref) -> bool {
        let mut len = 0;
        // SAFETY: the module is live and the length output is writable.
        unsafe {
            (self.get_module_inline_asm)(module as Raw, &mut len);
        }
        len != 0
    }
    pub(super) fn has_linker_options(&self, module: Ref) -> bool {
        // SAFETY: name has exactly the supplied length; module is live.
        unsafe {
            !(self.get_named_metadata)(module as Raw, c"llvm.linker.options".as_ptr(), 19).is_null()
        }
    }
}

pub(super) struct Session<'a> {
    pub(super) api: &'a Api,
    context: Raw,
    pub(super) module: Ref,
    pub(super) td: Ref,
}
impl<'a> Session<'a> {
    pub(super) fn parse(api: &'a Api, source: &[u8]) -> Result<Self, String> {
        // SAFETY: context and buffer are created through the loaded LLVM API.
        let context = unsafe { (api.context_create)() };
        let mut session = Self {
            api,
            context,
            module: 0,
            td: 0,
        };
        let mut module = std::ptr::null_mut();
        let mut error = std::ptr::null_mut();
        // SAFETY: LLVM copies source and takes ownership of the buffer; outputs are valid.
        let status = unsafe {
            let buffer = (api.create_memory_buffer_with_memory_range_copy)(
                source.as_ptr().cast(),
                source.len(),
                c"input.ll".as_ptr(),
            );
            (api.parse_ir_in_context)(context, buffer, &mut module, &mut error)
        };
        session.module = module as Ref;
        if status != 0 {
            return Err(api.message(error));
        }
        // SAFETY: parser succeeded; verifier returns diagnostics rather than aborting (action 2).
        let status = unsafe { (api.verify_module)(module, 2, &mut error) };
        let diagnostic = api.message(error);
        if status != 0 {
            return Err(diagnostic);
        }
        let layout =
            CString::new(api.text_property(session.module, "layout")).map_err(|e| e.to_string())?;
        // SAFETY: layout comes from the parsed LLVM module and is NUL-terminated.
        session.td = unsafe { (api.create_target_data)(layout.as_ptr()) as Ref };
        Ok(session)
    }
}
impl Api {
    fn message(&self, ptr: Raw) -> String {
        if ptr.is_null() {
            return String::new();
        }
        // SAFETY: parser/verifier returned an owned NUL-terminated diagnostic.
        unsafe {
            let text = CStr::from_ptr(ptr.cast()).to_string_lossy().into_owned();
            (self.dispose_message)(ptr);
            text
        }
    }
}
impl Drop for Session<'_> {
    fn drop(&mut self) {
        // SAFETY: each resource belongs to this session and is disposed once, in dependency order.
        unsafe {
            if self.td != 0 {
                (self.api.dispose_target_data)(self.td as Raw);
            }
            if self.module != 0 {
                (self.api.dispose_module)(self.module as Raw);
            }
            (self.api.context_dispose)(self.context);
        }
    }
}
