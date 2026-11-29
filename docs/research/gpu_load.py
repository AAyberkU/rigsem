"""GPU load for docs/research/load_test.py: hold VRAM and keep an NVIDIA GPU busy.

Needs only the driver (libcuda.so.1), no CUDA toolkit: a small PTX kernel is loaded through the
driver API with ctypes.

    python3 gpu_load.py MIB SECONDS
"""

import ctypes
import sys
import time

PTX = b"""
.version 7.0
.target sm_50
.address_size 64
.visible .entry spin(.param .u64 out, .param .u32 n)
{
  .reg .u32 %r<4>; .reg .u64 %p<2>; .reg .f32 %f<3>; .reg .pred %q;
  ld.param.u32 %r1, [n];
  mov.u32 %r2, 0; mov.f32 %f1, 0f3F800000;
L: fma.rn.f32 %f1, %f1, 0f3F800001, 0f00000001;
  add.u32 %r2, %r2, 1; setp.lt.u32 %q, %r2, %r1; @%q bra L;
  ld.param.u64 %p1, [out]; st.global.f32 [%p1], %f1;
  ret;
}
"""


def run(mib: int, deadline: float) -> str:
    """Hold `mib` MiB of VRAM and launch kernels until `deadline` (time.time()). Returns a note."""
    try:
        cu = ctypes.CDLL("libcuda.so.1")
    except OSError as e:
        return f"no libcuda.so.1 ({e})"

    def ck(r, what):
        if r != 0:
            raise RuntimeError(f"{what} failed: CUDA error {r}")

    ck(cu.cuInit(0), "cuInit")
    dev = ctypes.c_int()
    ck(cu.cuDeviceGet(ctypes.byref(dev), 0), "cuDeviceGet")
    ctx = ctypes.c_void_p()
    ck(cu.cuCtxCreate_v2(ctypes.byref(ctx), 0, dev), "cuCtxCreate")
    ptr = ctypes.c_uint64()
    ck(cu.cuMemAlloc_v2(ctypes.byref(ptr), ctypes.c_size_t(mib << 20)), "cuMemAlloc")
    ck(cu.cuMemsetD8_v2(ptr, 1, ctypes.c_size_t(mib << 20)), "cuMemset")
    mod = ctypes.c_void_p()
    ck(cu.cuModuleLoadData(ctypes.byref(mod), ctypes.c_char_p(PTX + b"\0")), "cuModuleLoadData")
    fn = ctypes.c_void_p()
    ck(cu.cuModuleGetFunction(ctypes.byref(fn), mod, b"spin"), "cuModuleGetFunction")
    out = ctypes.c_uint64(ptr.value)
    n = ctypes.c_uint32(2_000_000)
    params = (ctypes.c_void_p * 2)(
        ctypes.cast(ctypes.byref(out), ctypes.c_void_p), ctypes.cast(ctypes.byref(n), ctypes.c_void_p)
    )
    launches = 0
    while time.time() < deadline:
        ck(cu.cuLaunchKernel(fn, 4096, 1, 1, 128, 1, 1, 0, None, params, None), "cuLaunchKernel")
        ck(cu.cuCtxSynchronize(), "cuCtxSynchronize")
        launches += 1
    cu.cuMemFree_v2(ptr)
    cu.cuCtxDestroy_v2(ctx)
    return f"held {mib} MiB, {launches} kernel launches"


if __name__ == "__main__":
    mib = int(sys.argv[1]) if len(sys.argv) > 1 else 1024
    secs = float(sys.argv[2]) if len(sys.argv) > 2 else 6
    print(run(mib, time.time() + secs))
