//! A small ONNX Runtime session on the runtime sherpa-onnx already links into
//! the app (through `ort-sys` bindings, as Word Boost does), for models that
//! aren't in sherpa-onnx's format: Fluid Speech Mini's frontend, encoder,
//! decoder and joint network.

use crate::error::{CoreError, Result};
use ort_sys as ort;
use std::ffi::{CStr, CString};
use std::path::Path;
use std::ptr;

fn api() -> Result<&'static ort::OrtApi> {
    // SAFETY: OrtGetApiBase is provided by the ONNX Runtime linked through
    // sherpa-onnx; GetApi returns a static table or null for an unsupported
    // version.
    unsafe {
        let base = ort::OrtGetApiBase();
        if base.is_null() {
            return Err(CoreError::Transcription("ONNX Runtime unavailable".into()));
        }
        let api = ((*base).GetApi)(ort::ORT_API_VERSION);
        api.as_ref()
            .ok_or_else(|| CoreError::Transcription("ONNX Runtime is too old for Express".into()))
    }
}

/// Turn an `OrtStatus` into a `Result`, releasing it.
fn check(api: &ort::OrtApi, status: ort::OrtStatusPtr) -> Result<()> {
    if status.0.is_null() {
        return Ok(());
    }
    // SAFETY: a non-null status carries a message and must be released once.
    let message = unsafe {
        let m = CStr::from_ptr((api.GetErrorMessage)(status.0))
            .to_string_lossy()
            .into_owned();
        (api.ReleaseStatus)(status.0);
        m
    };
    Err(CoreError::Transcription(format!(
        "Express model: {message}"
    )))
}

/// Run options that end a run early when this thread's decode is cancelled
/// (see [`crate::cancel`]); null options when the decode can't be cancelled.
pub(crate) struct StopOnCancel {
    api: &'static ort::OrtApi,
    options: *mut ort::OrtRunOptions,
    hook: Option<crate::cancel::HookGuard>,
}

impl StopOnCancel {
    /// `Err` when the decode was already cancelled: the run is skipped.
    pub(crate) fn new(api: &'static ort::OrtApi) -> Result<Self> {
        if crate::cancel::cancelled() {
            return Err(crate::cancel::error());
        }
        let mut stop = Self {
            api,
            options: ptr::null_mut(),
            hook: None,
        };
        if crate::cancel::current().is_none() {
            return Ok(stop);
        }
        // SAFETY: an out-pointer for a new OrtRunOptions, released in Drop.
        check(api, unsafe { (api.CreateRunOptions)(&mut stop.options) })?;
        let address = stop.options as usize;
        stop.hook = Some(crate::cancel::on_cancel(move || {
            // SAFETY: the options live until Drop, which removes this hook
            // first (under the lock `cancel` calls hooks with).
            unsafe {
                let status = (api.RunOptionsSetTerminate)(address as *mut ort::OrtRunOptions);
                if !status.0.is_null() {
                    (api.ReleaseStatus)(status.0);
                }
            }
        }));
        Ok(stop)
    }

    pub(crate) fn as_ptr(&self) -> *const ort::OrtRunOptions {
        self.options
    }

    /// A failed run's error, or the cancel error when the run was stopped.
    pub(crate) fn explain(&self, error: CoreError) -> CoreError {
        if crate::cancel::cancelled() {
            crate::cancel::error()
        } else {
            error
        }
    }
}

impl Drop for StopOnCancel {
    fn drop(&mut self) {
        self.hook = None;
        if !self.options.is_null() {
            // SAFETY: created in `new` and released once; its hook is gone.
            unsafe { (self.api.ReleaseRunOptions)(self.options) };
        }
    }
}

/// How a session runs.
#[derive(Debug, Clone, Copy)]
pub struct SessionConfig {
    /// Intra-op threads; 0 leaves ONNX Runtime's default.
    pub threads: i32,
    /// Worker threads wait without spinning (small models run per token).
    pub spin: bool,
}

/// An input tensor borrowed for one run.
pub enum Input<'a> {
    F32(&'a [f32], &'a [i64]),
    I64(&'a [i64], &'a [i64]),
}

/// A float output, copied out of ONNX Runtime.
#[derive(Debug, Clone)]
pub struct Output {
    pub shape: Vec<usize>,
    pub data: Vec<f32>,
}

/// An int64 output, copied out of ONNX Runtime.
#[derive(Debug, Clone)]
pub struct OutputI64 {
    #[allow(dead_code)]
    pub shape: Vec<usize>,
    pub data: Vec<i64>,
}

/// A typed tensor output from [`Session::run_typed`].
#[derive(Debug, Clone)]
pub enum TensorOutput {
    F32(Output),
    I64(OutputI64),
}

impl TensorOutput {
    pub fn into_f32(self) -> Result<Output> {
        match self {
            Self::F32(o) => Ok(o),
            Self::I64(_) => Err(CoreError::Transcription(
                "Express model: expected float32 output tensor".into(),
            )),
        }
    }

    pub fn into_i64(self) -> Result<OutputI64> {
        match self {
            Self::I64(o) => Ok(o),
            Self::F32(_) => Err(CoreError::Transcription(
                "Express model: expected int64 output tensor".into(),
            )),
        }
    }
}

/// A loaded model. Runs are thread-safe in ONNX Runtime.
pub struct Session {
    api: &'static ort::OrtApi,
    env: *mut ort::OrtEnv,
    session: *mut ort::OrtSession,
    memory: *mut ort::OrtMemoryInfo,
}

// SAFETY: OrtSession::Run may be called concurrently; the other handles are
// only read after construction and released in Drop.
unsafe impl Send for Session {}
unsafe impl Sync for Session {}

impl Session {
    pub fn load(model: &Path, config: SessionConfig) -> Result<Self> {
        let api = api()?;
        let mut env = ptr::null_mut();
        let mut options = ptr::null_mut();
        let mut session = ptr::null_mut();
        let mut memory = ptr::null_mut();
        let id = CString::new("orttaai-express").expect("no NUL");
        #[cfg(windows)]
        let path: Vec<u16> = {
            use std::os::windows::ffi::OsStrExt;
            model.as_os_str().encode_wide().chain(Some(0)).collect()
        };
        #[cfg(not(windows))]
        let path = CString::new(model.to_string_lossy().as_bytes())
            .map_err(|_| CoreError::Transcription("bad model path".into()))?;
        // SAFETY: every out-pointer is checked through `check`; whatever was
        // built is released by Drop on error.
        let result = unsafe {
            (|| -> Result<()> {
                check(
                    api,
                    (api.CreateEnv)(
                        ort::OrtLoggingLevel::ORT_LOGGING_LEVEL_ERROR,
                        id.as_ptr(),
                        &mut env,
                    ),
                )?;
                check(api, (api.CreateSessionOptions)(&mut options))?;
                if config.threads > 0 {
                    check(api, (api.SetIntraOpNumThreads)(options, config.threads))?;
                }
                // Activations are freed between runs rather than kept in an
                // arena: the encoder's would hold hundreds of MB while idle.
                check(api, (api.DisableCpuMemArena)(options))?;
                check(api, (api.DisableMemPattern)(options))?;
                if !config.spin {
                    check(
                        api,
                        (api.AddSessionConfigEntry)(
                            options,
                            c"session.intra_op.allow_spinning".as_ptr(),
                            c"0".as_ptr(),
                        ),
                    )?;
                }
                // Opportunistically attach a GPU execution provider (DirectML on
                // Windows, CUDA on NVIDIA) when the linked ONNX Runtime supports
                // it, falling back silently to CPU if unavailable.
                try_append_gpu_provider(api, options);
                check(
                    api,
                    (api.CreateSession)(env, path.as_ptr() as *const _, options, &mut session),
                )?;
                check(
                    api,
                    (api.CreateCpuMemoryInfo)(
                        ort::OrtAllocatorType::OrtArenaAllocator,
                        ort::OrtMemType::OrtMemTypeDefault,
                        &mut memory,
                    ),
                )?;
                Ok(())
            })()
        };
        // SAFETY: options are copied into the session and no longer needed.
        unsafe {
            if !options.is_null() {
                (api.ReleaseSessionOptions)(options);
            }
        }
        let loaded = Self {
            api,
            env,
            session,
            memory,
        };
        result.map(|()| loaded)
    }

    /// Run with named inputs; returns the named float outputs in order.
    pub fn run(&self, inputs: &[(&CStr, Input<'_>)], outputs: &[&CStr]) -> Result<Vec<Output>> {
        self.run_typed(inputs, outputs)?
            .into_iter()
            .map(TensorOutput::into_f32)
            .collect()
    }

    /// Run with named inputs; returns typed (float32 or int64) outputs in order.
    pub fn run_typed(
        &self,
        inputs: &[(&CStr, Input<'_>)],
        outputs: &[&CStr],
    ) -> Result<Vec<TensorOutput>> {
        let api = self.api;
        let names_in: Vec<*const std::ffi::c_char> =
            inputs.iter().map(|(n, _)| n.as_ptr()).collect();
        let names_out: Vec<*const std::ffi::c_char> = outputs.iter().map(|n| n.as_ptr()).collect();
        let mut values: Vec<*mut ort::OrtValue> = vec![ptr::null_mut(); inputs.len()];
        let mut results: Vec<*mut ort::OrtValue> = vec![ptr::null_mut(); outputs.len()];
        // SAFETY: input tensors borrow caller slices that outlive the run (ONNX
        // Runtime never writes inputs); every OrtValue is released below.
        unsafe {
            let result = (|| -> Result<Vec<TensorOutput>> {
                for ((_, input), value) in inputs.iter().zip(values.iter_mut()) {
                    let (data, bytes, shape, kind) = match input {
                        Input::F32(d, s) => (
                            d.as_ptr() as *mut std::ffi::c_void,
                            std::mem::size_of_val(*d),
                            *s,
                            ort::ONNXTensorElementDataType::ONNX_TENSOR_ELEMENT_DATA_TYPE_FLOAT,
                        ),
                        Input::I64(d, s) => (
                            d.as_ptr() as *mut std::ffi::c_void,
                            std::mem::size_of_val(*d),
                            *s,
                            ort::ONNXTensorElementDataType::ONNX_TENSOR_ELEMENT_DATA_TYPE_INT64,
                        ),
                    };
                    check(
                        api,
                        (api.CreateTensorWithDataAsOrtValue)(
                            self.memory,
                            data,
                            bytes,
                            shape.as_ptr(),
                            shape.len(),
                            kind,
                            value,
                        ),
                    )?;
                }
                let stop = StopOnCancel::new(api)?;
                check(
                    api,
                    (api.Run)(
                        self.session,
                        stop.as_ptr(),
                        names_in.as_ptr(),
                        values.as_ptr() as *const *const ort::OrtValue,
                        values.len(),
                        names_out.as_ptr(),
                        names_out.len(),
                        results.as_mut_ptr(),
                    ),
                )
                .map_err(|e| stop.explain(e))?;
                results
                    .iter()
                    .map(|&value| read_tensor(api, value))
                    .collect()
            })();
            for v in values.iter().chain(results.iter()) {
                if !v.is_null() {
                    (api.ReleaseValue)(*v);
                }
            }
            result
        }
    }
}

/// Opportunistically enable a GPU execution provider (CUDA or DirectML) if the
/// linked ONNX Runtime exposes one. Never fails session creation on CPU-only builds.
unsafe fn try_append_gpu_provider(api: &ort::OrtApi, options: *mut ort::OrtSessionOptions) {
    if std::env::var_os("ORTTAAI_ONNX_CPU_ONLY").is_some() {
        return;
    }
    let mut providers: *mut *mut std::ffi::c_char = ptr::null_mut();
    let mut len: i32 = 0;
    let status = (api.GetAvailableProviders)(&mut providers, &mut len);
    if !status.0.is_null() {
        (api.ReleaseStatus)(status.0);
        return;
    }
    if providers.is_null() || len <= 0 {
        return;
    }
    let mut available: Vec<String> = Vec::with_capacity(len as usize);
    for i in 0..(len as usize) {
        let p = *providers.add(i);
        if !p.is_null() {
            available.push(CStr::from_ptr(p).to_string_lossy().into_owned());
        }
    }
    let rel = (api.ReleaseAvailableProviders)(providers, len);
    if !rel.0.is_null() {
        (api.ReleaseStatus)(rel.0);
    }

    for (ep_name, opt_name) in [
        ("CUDAExecutionProvider", c"CUDA"),
        ("DmlExecutionProvider", c"DML"),
    ] {
        if available.iter().any(|p| p == ep_name) {
            let st = (api.SessionOptionsAppendExecutionProvider)(
                options,
                opt_name.as_ptr(),
                ptr::null(),
                ptr::null(),
                0,
            );
            if st.0.is_null() {
                tracing::info!("Express ONNX using {ep_name}");
                return;
            }
            (api.ReleaseStatus)(st.0);
        }
    }
}

/// Copy a float32 or int64 tensor's shape and data.
///
/// # Safety
/// `value` must be a live tensor OrtValue.
unsafe fn read_tensor(api: &ort::OrtApi, value: *mut ort::OrtValue) -> Result<TensorOutput> {
    let mut info = ptr::null_mut();
    check(api, (api.GetTensorTypeAndShape)(value, &mut info))?;
    let mut count = 0usize;
    let mut rank = 0usize;
    let mut dims = Vec::new();
    let mut elem_type = ort::ONNXTensorElementDataType::ONNX_TENSOR_ELEMENT_DATA_TYPE_UNDEFINED;
    let shape = (|| -> Result<()> {
        check(api, (api.GetTensorElementType)(info, &mut elem_type))?;
        check(api, (api.GetTensorShapeElementCount)(info, &mut count))?;
        check(api, (api.GetDimensionsCount)(info, &mut rank))?;
        dims = vec![0i64; rank];
        check(api, (api.GetDimensions)(info, dims.as_mut_ptr(), rank))
    })();
    (api.ReleaseTensorTypeAndShapeInfo)(info);
    shape?;
    let shape_usize: Vec<usize> = dims.into_iter().map(|d| d.max(0) as usize).collect();
    let mut data: *mut std::ffi::c_void = ptr::null_mut();
    check(api, (api.GetTensorMutableData)(value, &mut data))?;
    match elem_type {
        ort::ONNXTensorElementDataType::ONNX_TENSOR_ELEMENT_DATA_TYPE_FLOAT => {
            let vec = if count == 0 {
                Vec::new()
            } else {
                std::slice::from_raw_parts(data as *const f32, count).to_vec()
            };
            Ok(TensorOutput::F32(Output {
                shape: shape_usize,
                data: vec,
            }))
        }
        ort::ONNXTensorElementDataType::ONNX_TENSOR_ELEMENT_DATA_TYPE_INT64 => {
            let vec = if count == 0 {
                Vec::new()
            } else {
                std::slice::from_raw_parts(data as *const i64, count).to_vec()
            };
            Ok(TensorOutput::I64(OutputI64 {
                shape: shape_usize,
                data: vec,
            }))
        }
        other => Err(CoreError::Transcription(format!(
            "Express model: unsupported output tensor type {other:?}"
        ))),
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // SAFETY: each handle was created by this session and is released once.
        unsafe {
            if !self.memory.is_null() {
                (self.api.ReleaseMemoryInfo)(self.memory);
            }
            if !self.session.is_null() {
                (self.api.ReleaseSession)(self.session);
            }
            if !self.env.is_null() {
                (self.api.ReleaseEnv)(self.env);
            }
        }
    }
}
