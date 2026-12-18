"""PyQBDI preload entry point. Only the child imports PyQBDI."""

import io
import json
import os
from struct import Struct
from zipfile import ZIP_DEFLATED, ZipFile

# Unsigned PC, address, byte count. A zero count encodes a branch and its outcome.
EVENT = Struct("<QQI")
PHASES = ("cold", "repeat")


# Preload needs the VM's Python bindings registered before it calls the hook.
if __name__ == "__main__":
    import pyqbdi as q


def pyqbdipreload_on_run(vm, start, stop):
    config = json.loads(os.environ["KEEL_PROFILE"])
    archive = ZipFile(config["result"], "x", compression=ZIP_DEFLATED, compresslevel=1)
    sites = set()
    stream = None
    phases = iter(PHASES)
    slide = start - config["main"]
    vm.removeAllInstrumentedRanges()
    if not vm.addInstrumentedModuleFromAddr(start) or not vm.recordMemoryAccess(q.MEMORY_READ_WRITE):
        raise RuntimeError("could not instrument the benchmark")
    resume = None
    imprecise = int(q.MEMORY_UNKNOWN_SIZE | q.MEMORY_MINIMUM_SIZE)

    def enter(vm, regs, fpr, data):
        nonlocal resume, stream
        if resume is None:
            resume = regs.lr
            stream = io.BufferedWriter(archive.open(next(phases), "w", force_zip64=True))
        return q.CONTINUE

    def observe(vm, regs, fpr, data):
        nonlocal resume
        if resume is None:
            return q.CONTINUE
        inst = vm.getInstAnalysis(q.ANALYSIS_INSTRUCTION)
        if inst.address == resume:
            stream.close()
            resume = None
            return q.CONTINUE
        pc = inst.address - slide
        if inst.isBranch and inst.mnemonic.startswith(("Bcc", "CBZ", "CBNZ", "TBZ", "TBNZ")):
            sites.add(pc)
            stream.write(EVENT.pack(pc, regs.pc != inst.address + 4, 0))
        for access in vm.getInstMemoryAccess():
            if not access.size or int(access.flags) & imprecise:
                raise RuntimeError(f"unknown memory access size at {pc:#x}")
            sites.add(pc)
            stream.write(EVENT.pack(pc, access.accessAddress, access.size))
        return q.CONTINUE

    vm.addCodeAddrCB(config["entry"] + slide, q.PREINST, enter, None)
    vm.addCodeCB(q.POSTINST, observe, None)
    if not vm.run(start, stop) or vm.getGPRState().x0 or resume is not None or next(phases, None):
        raise RuntimeError("expected two complete, checked benchmark calls")
    assembly = {}
    for pc in sites:
        inst = vm.getCachedInstAnalysis(pc + slide, q.ANALYSIS_DISASSEMBLY)
        assembly[pc] = " ".join(inst.disassembly.split()) if inst else ""
    archive.writestr("assembly.json", json.dumps(assembly))
    archive.close()
    # The program has returned from main. Do not resume the preloaded process.
    os._exit(0)
