# Rung 6: network

Design for rung 6 of `docs/virt-ladder.md`. Builds on rungs 1 to 5. Written
2026-12-13.

Items marked **(call)** are choices made here without discussion and are open
to correction.

## 1. What this rung delivers

The guest gets a virtio network card whose frames go out through the host's
physical NIC and come back in, while the host keeps its own network stack on
the same NIC.

Proof:

- the Debian guest obtains an address by DHCP without any guest-side change.
  The cloud-init seed loses the dummy-interface file rung 5 needed: with it
  present Debian leaves the real NIC alone;
- ssh from the workstation into the guest works and stays up under load;
- `apt-get update` and a package install succeed inside the guest;
- with the host stack active as well, host and guest each hold their own
  address and can reach each other;
- the same passes with the host on its virtio-net driver and on its e1000e
  driver.

Not in this rung: checksum or segmentation offload, more than one guest NIC,
VLANs, any performance target beyond a responsive ssh session.

## 2. What the host has today

Read from the tree on 2026-12-13. Each of these shapes the design.

- The NIC is not brought up at boot. It is probed and handed to the kernel
  only when userspace asks (`SYS_NET_CFG` activate), and there is no
  userspace in this repo.
- The driver is owned by the smoltcp interface. The raw-frame path and
  smoltcp both pop frames from the same receive queue; whoever polls first
  gets the frame. There is no demultiplexing of any kind.
- Nothing polls the NIC on its own. The stack only moves when a syscall
  drives it.
- e1000e accepts broadcasts and frames for exactly one MAC address, and no
  multicast. Promiscuous mode and further address filters are defined as
  constants but never programmed.
  virtio-net cannot change its filter either, since it refuses the control
  queue.
- The NIC's DMA region is the same 2 MiB block the storage drivers use, at
  overlapping offsets. Once the network is active, NIC and disk write over
  each other. This has stayed hidden because nothing so far uses both at
  once after boot; a guest with a disk and a NIC does.
- The raw-frame syscalls go straight to the driver.
- The virtio-net driver always reports its link as up. The host stack always
  uses DHCP; there is no switch for a static address or for leaving the stack
  off.
- The kernel crate cannot depend on the NIC or stack crates; they reach it
  through hooks the `bootloader` crate registers.

## 3. Approaches

**How guest and host share one NIC**

- *A small layer-2 switch in front of the driver (picked).* Three ports: the
  physical NIC, the host stack, the guest. A received frame goes to the port
  whose MAC it is addressed to, or to both local ports if it is broadcast or
  multicast. A frame sent by one local port to the other's MAC is delivered
  directly. A broadcast or multicast from a local port goes out the NIC and
  to the other local port, because nothing on the wire will send it back and
  the two could otherwise never find each other. Everything else goes out
  the NIC. This is what the roadmap asks for, and it degrades to a plain
  pass-through when the host stack is off.
- *Give the NIC to the guest outright.* Much less code, and enough for the
  soak, whose control channel is the host's serial line. The host loses its
  network for as long as the VM exists. It is the fallback if the switch
  turns into a time sink.
- *Route or NAT through the host stack.* smoltcp does not forward. Dropped.

**Where the switch lives**

- *Pure logic in `morpheus-net-stack`, wiring in the `bootloader` crate
  (picked).* The decision logic is host-testable there, and the wiring sits
  next to the driver and the stack, which the bootloader already owns. The
  kernel sees only a guest-port hook table, the same pattern as `NicOps`.
- *In the kernel.* It cannot name the driver or stack types.

**Who moves frames**

- *One kernel thread, the net pump, that polls while there is traffic and
  sleeps on a short host timer when there is none (picked).* Works with both
  host drivers as they are. Worst-case added latency is the sleep interval.
- *Interrupt-driven receive.* Better latency and no polling. e1000e already
  has a receive interrupt that can wake the pump; virtio-net has no
  interrupt support at all yet. Adopted for e1000e as a wake-up source,
  left as an optimisation for virtio-net.

## 4. Design

### 4.1 Host groundwork

Landed first, each with the existing matrix as its gate.

1. **Separate DMA for the NIC.** The NIC gets its own region from the DMA
   allocator instead of sharing the platform block with storage.
2. **Activation callable at boot, in two halves.** Bringing up the driver and
   starting the host stack become separate functions the VM start stage can
   call; a key in `vm.cfg` says whether the host stack runs. The syscall path
   keeps working and calls both.
3. **Receive filter.** e1000e gains a second receive address entry for the
   guest MAC, and accepts all multicast while a guest NIC exists, since guest
   IPv6 depends on it. **(call)** The entry is read back after writing, and if
   it did not stick the driver switches to promiscuous mode by itself. That is
   expected on some board chips, where the management engine owns those
   entries. For the host's virtio-net driver nothing changes: QEMU's device
   is expected to accept all frames unless told otherwise through the control
   queue, which the driver never negotiates. That is QEMU behaviour and gets
   its own check early on.

### 4.2 The switch

- Lives in `morpheus-net-stack` as a module with no hardware knowledge: it
  is handed frames with a source port and returns which ports each goes to.
- Port MACs: the NIC's own for the host stack; for the guest a locally
  administered address derived from it, overridable in the VM config.
- Per-port bounded queues for the two local ports. A full queue drops the
  frame and counts it.
- The smoltcp device adapter reads from and writes to the host port instead
  of the driver. So do the raw-frame syscalls. **(call)** They are used only
  by the private userland, which keeps seeing the host's own traffic and
  broadcasts but not the guest's. The switch is in the path only while a VM
  has a NIC; otherwise everything works exactly as today.
- Frames are limited to 1514 bytes, the limit both host drivers already
  have.

### 4.3 The net pump

A kernel thread started with the first VM that has a NIC. It belongs to the
kernel glue, which can create threads, arm timers and reach the guest's
device. What it cannot reach, the driver, the switch and the stack, it drives
through the hooks of section 4.4.

Each pass: call the poll hook, which refills the driver's receive ring, reaps
transmit completions, moves a bounded number of frames between driver, switch
and host stack, and drives the stack; then take frames the guest queued for
sending from its transmit virtqueue and hand them to the guest port; then
take frames waiting on the guest port, put them into the guest's receive
virtqueue and raise its interrupt. The bound matters because the net state
lock is held with interrupts off.

If a pass moved nothing, the thread sleeps on a host one-shot timer (from
rung 4) for a short interval, and is woken early by a guest transmit kick
or, on e1000e, by the receive interrupt.

### 4.4 The guest port hook

The bootloader registers one small table with the kernel: poll (returns
whether anything moved), send a frame from the guest port, receive a frame
for the guest port, read the guest MAC, link state. The kernel in turn offers
one function to wake the pump, which the e1000e interrupt hook calls. The
glue wraps the send and receive half as the `NetBackend` the device model
wants.

### 4.5 The virtio-net device

In `morpheus-vmm`, on the virtio-over-PCI transport from rung 5.

- Device ID for a modern network device, two queues (receive, transmit),
  256 entries each.
- Features offered: version 1, MAC, link status. **(call)** No checksum or
  segmentation offload, no mergeable receive buffers, no control queue, no
  event index. Each is a performance feature with its own corner cases;
  none is needed for the proof. MorpheusX's own virtio-net driver refuses
  most of them anyway, so this set is also what the inner MorpheusX needs.
- Receive: take a buffer chain from the guest, write the 12-byte header
  and the frame, return it. The header is zero except for its buffer count,
  which the specification fixes at 1 here. No buffer available means the
  frame is dropped and counted.
- Transmit: read the header and ignore it, gather the frame from the chain,
  reject anything over 1514 bytes, hand it to the backend.
- A transmit kick does no work in the exit handler; it wakes the pump.
- Interrupts go through the transport: MSI-X when the guest enabled it,
  the legacy line otherwise.

**Reset and drain (correction, review 2026-12-18).** The pump is this
device's worker and has the same shape as the disk worker, so the reset and
drain rules of rung 5 section 4.4 apply unchanged: a status write of 0 bumps
the device generation under the VM lock and returns; the pump touches the
guest's virtqueues and buffers only while it holds the device's DMA
ownership token; a frame popped from the transmit queue or taken for the
receive queue in an older generation is dropped and counted, never written to
the guest or sent; the pump finishes the reset and only then lets the status
read 0. In addition, the pump never holds the net state lock and the VM lock
together, and never touches guest memory under the net state lock: frames
cross between the guest port queue and the virtqueues outside it. Received
and transmitted buffers are validated by the buffer rule of rung 5 4.4.

- Invariant: after the status reads 0, no frame from before the reset is
  written into guest memory, put on the wire or completed in the used ring;
  no reset waits under the VM lock or the net state lock.
- Real stimulus: the Debian guest takes its interface down and up and
  unbinds and rebinds the virtio-net driver in a loop while a ping flood or
  an `iperf`-style stream runs through it, with the host stack active.
- Observable outcome: counters of resets, stale frames dropped and the
  longest drain; ssh from the workstation still works after the loop; the
  host stack keeps its address.
- Negative control: a debug build without the generation check must show a
  used-ring write after a reset in the host-side per-generation count; one
  that drains under either lock must hang the loop, caught by the cell's
  timeout.
- Remaining prerequisite: the rung 5 reset protocol and worker threads, the
  pump, the switch and the hook table.
- Status: design only, not implemented, not tested.

## 5. Failure handling

- A malformed or looping descriptor chain marks the device as needing reset
  and stops queue processing; it never loops or reads outside guest memory.
- Host NIC link loss is reflected in the device's link status bit on e1000e.
  The host's virtio-net driver cannot tell and always reports link.
- Backpressure is always a drop with a counter, never a block: the pump
  must not stall the host stack because a guest stopped taking frames.
- Counters for every drop reason are printed on request, since "the network
  is slow" is otherwise undiagnosable.

## 6. Testing

- **Host tests, switch:** unicast to each port, broadcast fan-out, hairpin
  between local ports, unknown unicast, full queues, frame size limits.
- **Host tests, device:** receive and transmit against fake queues in fake
  guest memory with a loopback backend; hostile chains.
- **Regression:** the existing e1000e matrix cell and a boot with disk and
  NIC both active, which is the case the DMA overlap would have broken.
- **Boot cells:** Debian with a NIC under QEMU user networking with a port
  forward to the guest's ssh; once with the host on virtio-net and once on
  e1000e.
- **Oracle:** the same image on QEMU with a virtio-net device, comparing
  negotiated features, link state and interface naming as the guest
  reports them.

## 7. Risks and unknowns

- Polling latency may make ssh feel sluggish under nested virtualization.
  The sleep interval is the first knob; receive interrupts for the host
  virtio-net driver are the real fix if needed.
- Two DHCP clients behind QEMU's user network get addresses in request
  order. One cell runs with the host stack off. The cell with both active
  forwards one workstation port to each of the first two addresses and tries
  both.
- The DMA overlap fix changes long-standing driver setup. It is small but
  touches boot-critical code.
- Real e1000e hardware arrives only in rung 9; the receive-address change
  and its fallback are proven on QEMU's model until then.

## 8. Left to the builder

- Queue depths and the pump's sleep interval.
- How the guest MAC is derived.
- The hook table's exact shape.
