# bmtpsdk / Bmtp MCU wire format — recovered from the vendor binary

Status: **recovered and validated against captured vendor traffic.**
Source of truth: `/home/johannes/src/homeassistant/emaldo-capture/firmware/ota/iot-v2.35.3-reference.bin`
(Go 1.24.1, ELF32 little-endian ARMv7, 31 260 820 bytes). The binary was opened read-only;
`app/src/` was not modified.

## 0. Bottom line

The frame our driver emits (`app/src/mcu_proto.rs::encode`) is **byte-for-byte identical**
to what the vendor firmware emits, and the field order / length field / checksum are all
**confirmed** by the binary *and* by a real captured vendor frame
(`00 00 01 06 00 15 00 05 10 00 00 06`, see §7).

So **the framing is not why Bmtp gets no answers on PC1.** Two non-framing points
matter (details in §9):

1. **PC1 does not use Bmtp on `McuAddr` (`/dev/ttymxc2`) or on `/dev/mcu1`.** Vendor
   `app` only opens Bmtp `McuAddr` when `IotReader.Version() == 1` (HP5000 `BmtMcu`
   feature, or hosts without CH9344 ports such as QEMU). On `PC1-BAK15-HS10` with
   CH9344 present `Version == 2` and `Sidecar` is used instead (sysfs/Din on
   `/dev/mcu1`, ymodem `updata_mode` for OTA). When `McuAddr` *is* used, its default
   baud without `:BAUD` is **57600** 8N1, not 9600 (`serudp.ParseAddr` +
   `serial.buildOptions`). Our `config.rs` defaults to `mcu_port = /dev/mcu1`
   (`mcu_driver.ko`), which never delivers Bmtp because every write is wrapped as
   a LoRa TX frame.
2. **our decoder is stricter than the vendor's** — the vendor never validates
   `ProtocolVersion` or `Platform`; `decode()`/`Splitter` drop any reply whose
   `frame[0] != 0x00` or `frame[2] != 0x01`. A reply with another platform byte
   would be silently discarded.

Additionally, `TYPE_ERROR = 0x02` is **not a wire value**: errors are sent as type `1` and
flagged out-of-band (§6). Harmless for us today (`is_response()` accepts both) but wrong as a
wire constant.

---

## 1. How the addresses below were obtained (reproducible)

The file is a normal `EXEC`/`ARM` ELF — section headers are intact, only `.symtab` is stripped:

```
[Nr] Name         Type     Addr       Off        Size
[ 1] .text        PROGBITS 00011000   001000     0xeb8b14
[ 2] .rodata      PROGBITS 00ed0000   00ec0000   0x500f01
[ 6] .gopclntab   PROGBITS 013df4f0   013cf4f0   0x95ed64
```

* Mapping used everywhere below: **`file offset = vaddr - 0x10000`** for both loadable
  segments (`.text` vaddr `0x11000` ↔ off `0x1000`; `.rodata` vaddr `0x00ed0000` ↔ off `0x00ec0000`).
* Symbol names were recovered from `.gopclntab` (Go 1.20+ header, magic `0xfffffff1`,
  `nfunc = 41908`, `textStart = 0x11000`). Two non-obvious details, for anyone redoing this:
  * `functab[i].funcoff` is relative to the **functab region** (`pclntab_base + pclnOffset`),
    *not* to the `pcHeader` base, and
  * `structField.Name` in the type metadata holds an **absolute vaddr** of the reflect
    `name` record, while `_type.Str` / `PtrToThis` are ordinary offsets from the types base
    (`0x00ed0000`, confirmed because `Message.PtrToThis + 0xed0000 == &*bmtp.Message`).
* `structType` on 32-bit: `Size@+0, PtrBytes@+4, Hash@+8, TFlag@+12, Align@+13,
  FieldAlign@+14, Kind@+15, Equal@+16, GCData@+20, Str@+24, PtrToThis@+28, PkgPath@+32,
  Fields{ptr@+36,len@+40,cap@+44}`; each `structField` is 12 bytes `(name, type, offsetAnon)`.
* Disassembly: `arm-none-eabi-objdump -d -z --start-address=… --stop-address=… <bin>`
  (Go emits A32, not Thumb; `e12fff3x` decodes as `blx rN` but objdump prints `msr SP_hyp, …`).

## 2. Functions disassembled

All offsets are the function entry. "file" = offset inside the `.bin`.

| vaddr | file | size | symbol |
|---|---|---|---|
| `0x004c0140` | `0x004b0140` | 76 | `bmtp.(*Message).Err` |
| `0x004c018c` | `0x004b018c` | 44 | `bmtp.(*Message).IsReq` |
| `0x004c01b8` | `0x004b01b8` | 56 | `bmtp.(*Message).IsResp` |
| `0x004c01f0` | `0x004b01f0` | 104 | `bmtp.(*Message).CmdBytes` |
| `0x005fb834` | `0x005eb834` | 284 | `bmtp/codec.readTowerMsgType` |
| `0x005fb950` | `0x005eb950` | 168 | `bmtp/codec.readTowerHeaders` |
| `0x005fb9f8` | `0x005eb9f8` | 472 | `bmtp/codec.towerToBmtp` |
| `0x005fbbd0` | `0x005ebbd0` | 180 | `bmtp/codec.(*Codec).Marshal` (wire → bytes) |
| `0x005fbd90` | `0x005ebd90` | 356 | `bmtp/codec.writeTowerMsgType` |
| `0x005fbef4` | `0x005ebef4` | 268 | `bmtp/codec.writeTowerHeaders` |
| `0x005fc000` | `0x005ec000` | 364 | `bmtp/codec.bmtpToTower` (bytes → wire) |
| `0x005fc16c` | `0x005ec16c` | 188 | `bmtp/codec.(*Codec).Unmarshal` |
| `0x00bc1000` | `0x00bb1000` | 376 | `bmtp/xorsum.(*XorsumCodec).Marshal` |
| `0x00bc1178` | `0x00bb1178` | 172 | `bmtp/xorsum.(*XorsumCodec).Unmarshal` |
| `0x00bc1564` | `0x00bb1564` | 196 | `bmtp/xorsum.validFrame` |
| `0x00bc1628` | `0x00bb1628` | 552 | `bmtp/xorsum.(*Splitter).Split` |
| `0x00bc1850` | `0x00bb1850` | 452 | `bmtp/xorsum.(*xorsum).trim` |
| `0x00bc03a8` | `0x00bb03a8` | 228 | `bmtp/splitter.(*Splitter).Split` |
| `0x00bc048c` | `0x00bb048c` | 752 | `bmtp/splitter.(*Splitter).splitPlain` |
| `0x00bc0c90` | `0x00bb0c90` | 288 | `bmtp/splitter.(*Splitter).classifyFrame` |
| `0x00607f90` | `0x005f7f90` | 444 | `bmtpsdk.(*bmtpSdk).ReadGlobalErr` |
| `0x00607cb4` | `0x005f7cb4` | 732 | `bmtpsdk.(*bmtpSdk).InverterFcr` |
| `0x006088f4` | `0x005f88f4` | 444 | `bmtpsdk.(*bmtpSdk).ReadTotalBatteryInfo` |
| `0x00608ab0` | `0x005f8ab0` | 444 | `bmtpsdk.(*bmtpSdk).ReadBatteryInfoByIndex` |
| `0x0060a138` | `0x005fa138` | 444 | `bmtpsdk.(*bmtpSdk).ReadBSensorRegister` |
| `0x00609a4c` | `0x005f9a4c` | 440 | `bmtpsdk.(*bmtpSdk).ReadBootStatus` |

Key data objects: `bmtp.Message` type descriptor at vaddr `0x010f47e8`
(file `0x10e47e8`), its `structField[9]` array at `0x010f4828` (file `0x10e4828`),
`*bmtp.Message` at `0x010ac848`, and the xorsum "skip prefix" constant
`uint32 = 3` at vaddr `0x01d4132c` (file `0x1d3132c`).

## 3. The wire struct: `bmtp.Message` (authoritative)

Parsed straight out of the type metadata at `0x010f47e8` (`Size = 24`, `Kind = 25` = Struct,
`Fields.len = 9`). This is not inferred from code — it is the reflection data the Go runtime
itself uses.

```
struct @ 0x10f47e8: size=24 kind=25
  PkgPath nameOff=0x0  Fields ptr=0x10f4828 len=9
  +0   ProtocolVersion    tag=''               type=Uint8    size=1
  +1   Type               tag=''               type=Uint8    size=1
  +2   Platform           tag=''               type=Uint8    size=1
  +4   Length             tag='len:"len"'      type=Uint16   size=2
  +6   Id                 tag='span:"len"'     type=Uint16   size=2
  +8   Command            tag='span:"len"'     type=Uint16   size=2
  +10  CommandVersion     tag='span:"len"'     type=Uint8    size=1
  +11  Encryption         tag='span:"len"'     type=Uint8    size=1
  +12  Data               tag='span:"len"'     type=Slice    size=12 elem=1xUint8
```

so the Go declaration is:

```go
type Message struct {
	ProtocolVersion uint8
	Type            uint8
	Platform        uint8
	Length          uint16 `len:"len"`
	Id              uint16 `span:"len"`
	Command         uint16 `span:"len"`
	CommandVersion  uint8  `span:"len"`
	Encryption      uint8  `span:"len"`
	Data            []byte `span:"len"`
}
```

### Byte layout on the wire (declaration order, little-endian, no padding)

| offset | size | field | notes |
|---|---|---|---|
| 0 | 1 | `ProtocolVersion` | `0x00` in every observed frame |
| 1 | 1 | `Type` | `0x00` request, `0x01` response (see §6) |
| 2 | 1 | `Platform` | `0x01` = MCU |
| 3 | 2 | `Length` | u16 LE = **6 + len(Data)** = bytes from `Id` through `Data` |
| 5 | 2 | `Id` | u16 LE, request/response correlation id |
| 7 | 2 | `Command` | u16 LE, see §8 |
| 9 | 1 | `CommandVersion` | `0x00` |
| 10 | 1 | `Encryption` | `0x00` |
| 11 | `Length-6` | `Data` | payload |
| `Length+5` | 1 | *(XOR checksum)* | appended by the `xorsum` transport layer, §5 |

Total frame length = `Length + 6`.

`Length` deliberately **excludes** `ProtocolVersion`/`Type`/`Platform` (3 bytes), its own 2
bytes, and the checksum byte. It covers exactly `Id..Data`. That is what the struct tags say
(`Length` is the `len:` field; `Id`, `Command`, `CommandVersion`, `Encryption`, `Data` are the
`span:"len"` group) and the splitter agrees (§5).

## 4. Encoding rules (from the codec)

* Field order = declaration order. `Span` groups are contiguous by construction, which is why
  `Length` can be a simple byte count.
* Integers are little-endian and fixed-size: `binary.littleEndian.Uint16` is the very function
  the splitter calls (`0x0015f5ec`); `CmdBytes` proves the LE byte order for `Command`:

```
; bmtp.(*Message).CmdBytes  @ 0x004c01f0   (file 0x004b01f0)
4c0214: bl  0x9cab8            ; runtime.makeslice(uint8, 2, 2)
4c0220: ldrh r1, [r1, #8]      ; u16 at Message+8  == Command
4c0224: e7e72451               ; ubfx r2, r1, #8, #8   (high byte)
4c0228: strb r1, [r0]          ; out[0] = cmd & 0xff
4c022c: strb r2, [r0, #1]      ; out[1] = cmd >> 8
```

* `bmtpToTower` writes the same two fields as 2-byte LE blobs and copies `Data`
  (`Msg+12 ptr / +16 len / +20 cap`) into the out-structure:

```
; bmtp/codec.bmtpToTower @ 0x005fc000  (file 0x005ec000)
5fc028: ldrh r0, [r0, #8]      ; Command
5fc030: e7e70450               ; ubfx r0, r0, #8, #8
5fc060: strb r1, [r0]          ; [lo]
5fc068: strb r1, [r0, #1]      ; [hi]
5fc0c0: ldrh r2, [r1, #6]      ; Id
5fc0c8: strb r2, [r0]          ; [lo]
5fc0cc: strb r3, [r0, #1]      ; [hi]
5fc114: ldr  r1, [r0, #16]     ; Data.len
5fc11c: ldr  r0, [r0, #12]     ; Data.ptr
```

* `towerToBmtp` is the mirror image on decode and pins the three "constant" header bytes:

```
; bmtp/codec.towerToBmtp @ 0x005fb9f8  (file 0x005eb9f8)
5fba4c: strh r1, [r2, #6]      ; Message.Id        <- 2 host-order bytes from the tower msg
5fba78: bl   0x5fb834          ; readTowerMsgType  -> Message.Type (strb [msg+1])
5fbaec: r3 = [sp,#20]          ; the new *bmtp.Message
5fbaf0: strb r2, [r3]          ; Message.ProtocolVersion = 0   <-- literal #0
5fbaf4: strb r2, [r3, #10]     ; Message.Encryption      = 0   <-- literal #0
5fbaf8: strh r1, [r3, #8]      ; Message.Command   <- binary.LittleEndian.Uint16(tower.cmd)
5fbb04: bl   0x5fb950          ; readTowerHeaders  -> Message.Platform (strb [msg+2])
5fbb1c: str  r1, [r3, #16]     ; Message.Data.len
5fbb20: str  r2, [r3, #20]     ; Message.Data.cap
5fbb44: str  r0, [r3, #12]     ; Message.Data.ptr
```

  `CommandVersion` is never assigned anywhere on the decode path — it stays zero, matching the
  observed `0x00` at byte 9.

* `Codec.Marshal` serialises a `*bmtp.Message` value with the generic tagged codec
  (`runtime.newobject` of `0x010ac848` = `*bmtp.Message`, handed to
  `encoding.Encoding.Marshal` at `0x005fbc34..0x005fbc40`), so no per-command framing exists:
  every command uses this same 11-byte header.

## 5. Transport layers

Three thin layers sit between the message and the UART:

```
serial bytes -> bmtp/splitter.(*Splitter).Split   cuts on Length at [3:5];
                                                  splitValidated() if a FrameValidator is
                                                  installed, else splitPlain()
             -> [FrameValidator = bmtp/xorsum.validFrame]  XOR check over [3, len-1)
             -> bmtp/xorsum.(*xorsum).trim             strips the trailing XOR byte
             -> bmtp/codec.(*Codec)                    bmtp.Message <-> bytes
```

`(*Splitter).Split` at `0x00bc03a8` dispatches on `s.validator != nil` (`ldr r1,[r0,#24]`,
`bl 0xbc077c` for `splitValidated`, `bl 0xbc048c` for `splitPlain`); `bmtp/xorsum` supplies
the validator and the `trim`. The exact composition of the two splitter implementations is
`[INFERENCE]`; the arithmetic they both use (`Length + 5`) is directly confirmed below.

### 5.1 Frame length, and where the checksum byte sits

```
; bmtp/splitter.(*Splitter).splitPlain @ 0x00bc048c  (file 0x00bb048c)
bc05d4: add  r0, r0, #3        ; &buf[3]
bc05e8: str  r0, [sp, #4]
bc05ec: mov  r0, #2
bc05f0: str  r0, [sp, #8]      ; len = 2
bc05f8: bl   0x15f5ec          ; binary.littleEndian.Uint16
bc05fc: ldrh r0, [sp, #16]     ; r0 = Length
bc0600: add  r0, r0, #5        ; frameSize = Length + 5     <-- inner bmtp frame
bc060c: blt  0xbc0678          ; need more bytes -> pend
```

`Length + 5` excludes the trailing XOR byte (the `xorsum` layer above owns it), so the **total
on the wire is `Length + 6`** — exactly what our `encode()` produces and `decode()` requires.

### 5.2 Checksum: XOR of bytes `[3, len-1)`, appended last

```
; bmtp/xorsum.validFrame @ 0x00bc1564  (file 0x00bb1564)
bc1574: ldr  fp, [pc, #168]    ; -> 0x01d4132c
bc1578: ldr  r0, [fp]          ; r0 = 3   <-- skip prefix length
bc157c: ldr  r3, [sp, #20]     ; len(frame)
bc1580: cmp  r3, r0
bc1584: ble  0xbc15c8          ; len <= 3 -> false
bc1590: cmp  r2, r1            ; bounds checks on len-1
bc15b8: sub  r3, r3, #1        ; count = len - 3 - 1
bc15e0: ldrb r6, [r0, r4]
bc15dc: eor  r5, r5, r6        ; x ^= buf[3+i]
bc15f4: cmp  r1, r0            ; x == buf[len-1] ?
```

The constant at vaddr `0x01d4132c` is **`3`** (verified by reading the file at `0x1d3132c`), so
the coverage is `buf[3 : len-1]` — i.e. **from the low byte of `Length` through the last payload
byte, excluding the trailing checksum byte itself**. `bmtp/xorsum.(*xorsum).trim`
(`0x00bc1850`) repeats the same computation before returning `buf[:len-1]`.

`(*XorsumCodec).Marshal` (`0x00bc1000`) is the write side: after the inner codec returns, it
XORs the produced bytes, `growslice`s by one and stores the result at `buf[len(b)]`
(`0x00bc10e4` loop, `0x00bc113c: strb r6, [r2, r5]`).

## 6. `Type` values, and how errors are really signalled

```
; bmtp.(*Message).IsReq  @ 0x004c018c :  return m.Type == 0
; bmtp.(*Message).IsResp @ 0x004c01b8 :  return m.Type == 1 || m.Type == 2
; bmtp.(*Message).Err    @ 0x004c0140 :  if m.Type == 2 { return <error> }

; bmtp/codec.readTowerMsgType @ 0x005fb834  (file 0x005eb834)
5fb850: ldrb r1, [r0]          ; wire type byte
5fb854: cmp  r1, #0
5fb858: beq  0x5fb870          ; 0 -> Message.Type = 0
5fb868: cmp  r1, #2
5fb86c: bne  0x5fb880          ; (any value != 1/2 -> Type = 0)
5fb870: mov  r0, #0
5fb878: strb r0, [r1, #1]      ; msg.Type = 0
...
5fb888: cmp  r1, #1
5fb890: bne  done              ; wire type 1 -> response path
5fb8a8: bl   0x971bc           ; runtime.convTslice  (error text from tower headers)
5fb8f8: bl   0x13bdb8          ; fmt.Errorf
5fb910: cmp  r0, #0
5fb918: mov  r0, #2
5fb920: strb r0, [r1, #1]      ; error present  -> msg.Type = 2
5fb928: mov  r0, #1
5fb930: strb r0, [r1, #1]      ; otherwise       -> msg.Type = 1
```

* On the wire there are only **two** type values: `0x00` = request, `0x01` = response.
* `Message.Type == 2` (`TYPE_ERROR`) is **synthesised in memory** from an out-of-band error
  carried in the tower headers, never received as a byte.
* `writeTowerMsgType` confirms the symmetry: `Type 0 -> 0`, `Type 1 -> 1`, `Type 2 -> 1`
  (`0x005fbdd8..0x005fbe64`).

## 7. Validation against real captured vendor traffic

Captured from the vendor app talking to `/dev/ttymxc2`
(`emaldo-capture/STATE.md:2499,2594`, `HANDOFF_EMULATOR.md:240`):

```
00 00 01 06 00 15 00 05 10 00 00 06
```

| bytes | field | value |
|---|---|---|
| `00` | `ProtocolVersion` | 0 |
| `00` | `Type` | 0 = request |
| `01` | `Platform` | 1 = MCU |
| `06 00` | `Length` | 6 → 6 + 0 bytes of `Data` |
| `15 00` | `Id` | 0x0015 |
| `05 10` | `Command` | 0x1005 = `ReadTotalBatteryInfo` |
| `00` | `CommandVersion` | 0 |
| `00` | `Encryption` | 0 |
| — | `Data` | empty |
| `06` | XOR | `06^00^15^00^05^10^00^00 = 0x06` ✔ |

The next frame in the same capture is `00 00 01 06 00 17 00 00 10 00 00 01`:
`Length=6, Id=0x0017, Command=0x1000 (ReadGlobalErr)`, XOR `06^17^10 = 0x01` ✔.
The `Id` counter is shared across commands (0x15 for the 0x1005 poll, 0x17 for the 0x1000
poll) and increments; ~4 s cadence.

Both decode correctly under the schema in §3 and neither has any prologue beyond the 3 field
bytes — there is **no separate `00 00 01` preamble**.

## 8. Command numbering

`bmtpsdk` builds `Command` from a 2-byte little-endian literal. The pattern in every request
builder is `runtime.makeslice(uint8,2,2)` then two `strb`s:

```
; bmtpsdk.(*bmtpSdk).ReadTotalBatteryInfo @ 0x006088f4  (file 0x005f88f4)
6089cc: mov  r1, #5
6089d0: strb r1, [r0]          ; low  = 0x05
6089d4: mov  r1, #16
6089d8: strb r1, [r0, #1]      ; high = 0x10   => Command = 0x1005
```

Recovered map (high byte = class, low byte = index):

| Command | symbol | | Command | symbol |
|---|---|---|---|---|
| `0x0001` | InverterControl | | `0x1000` | ReadGlobalErr |
| `0x0002` | BatteryShipControl | | `0x1001` | ReadOutputPower |
| `0x0003` | BatterySetting | | `0x1002` | ReadInputPower |
| `0x0004` | GlobalLoadControl | | `0x1003` | ReadMcuInfo |
| `0x0005` | MpptControl | | `0x1004` | ReadInverterInfoByIndex |
| `0x0006` | LInControl | | `0x1005` | ReadTotalBatteryInfo |
| `0x0007` | EvControl | | `0x1006` | ReadBatteryInfoByIndex |
| `0x0008` | EvGunControl | | `0x1007` | ReadGlobalLoadStatus |
| `0x0009` | CaseAccsControl | | `0x1008` | ReadMpptStatus |
| `0x000a` | WriteInverterRegister | | `0x1009` | ReadLInMode |
| `0x000b` | ResetModule | | `0x100a` | ReadEvGunStatus |
| `0x000d` | WriteMultiInvertersRegister | | `0x100c` | ReadBatteryAccsStatusByIndex |
| `0x0010` | ResetInverter | | `0x100d` | ReadCaseAccsStatusByIndex |
| `0x0015` | WriteM2p2ChargePower | | `0x100e` | ReadCaseInfo |
| `0x0016` | InverterFcr | | `0x100f` | ReadSystemStatus |
| `0x2000`–`0x200c` | event pushes (ShutdownEvent … BootEvent) | | `0x1010` | ReadBootStatus |
| `0x3000`–`0x3002` | OtaStart / OtaData / OtaEnd | | `0x1011` | ReadHardwareVersion |
| | | | `0x1012` | ReadInverterRegister |
| | | | `0x1014` | ReadEvData |
| | | | `0x1015` | ReadBSensorRegister |
| | | | `0x1019` | ReadLInAdvancedData |

Note `InverterFcr` and `WriteM2p2ChargePower` are **`0x0016`/`0x0015`** — control-class, *not*
`0x10xx`. The read poll set our driver uses (`0x1000/0x1003/0x1004/0x1005/0x100A/0x100E`) is
correct.

`0x0016 InverterFcr` (`bmtpsdk.(*bmtpSdk).InverterFcr` @ `0x607cb4`, dispatched by
`fcrctrl/adapter/bmtp` → `base.ExecuteFcr` → `sendCommand`) carries
`bmtp.InverterFcrReq` (embedded `InverterNotComplexFcrReq{Select, MaxPower u16,
FcrKind u16, OutputLimit u16, InputLimit u16, FcrTestCase u16, SineCycleTime u16,
SineTotalCycles u16}`, `MaxDComplexPower map[MCUFcrKind]u16`, `IsComplex bool`,
`GroupId string`, `LogFormat`, `PQFrequency`, `StartTime`/`EndTime time.Time`,
`MFRRLogExtendDuration`/`RampUp`/`RampDown time.Duration`) and returns
`bmtp.InverterFcrRsp` (per inverter 1..3: `NemToggle`, `AemToggle`, `FcrValue`,
`FcrTestCase`, `FcrTestSineCycleTime`, `FcrTestSineTotalCycles`). `bmtp/encoding`
is a reflection encoder (`(*Encoder).write` @ `0x5f8508`) over structs, maps,
slices, strings and little-endian ints. `lce`'s grid-rewards fast path drives
the HiSolar/BST setpoint registers directly over Modbus instead (see
[`GRID_REWARDS.md`](GRID_REWARDS.md) §5, Option A vs B); a live/bench capture of
`0x0016` is still needed before implementing an MCU-offload backend.

## 8b. Module reset (`ResetModule`, 0x000b) — the vendor's stuck-battery remedy

Status: **confirmed statically (Go type metadata + `cloudr` route chain) and
captured live in the emulator** (vendor app v2.35.3 → `/dev/ttymxc2`). Full
investigation log: `bucket/RESET_MODULE_RE.md`.

A battery pack that is **present/addressable on CAN but stops reporting** (no
basic data) is reset by the vendor app through the **housekeeping MCU over
Bmtp (`0x000b`)**, not by a CAN frame. The app never emits `0x000b`
spontaneously — there is no automatic battery `maybeResetModule` in the
firmware (the only `maybeResetModule` symbol belongs to the 4G modem driver,
`gsmmodules.(*simcomModem)`). It is sent only when commanded via `cloudr`.

### Request payload: 2 bytes `[Module, Index]`

Recovered from Go type metadata (`bmtp.ResetModuleReq`, size = 2, no tags):

| offset | size | field | type | meaning |
|---|---|---|---|---|
| 0 | 1 | `Module` | `bmtp.ResetModuleModule` (`uint8`) | `0x00` = housekeeping MCU itself; `0x01` = battery pack |
| 1 | 1 | `Index` | `uint8` | 0-based battery index (`0`, `1`, `2`, …); `0x00` for MCU reset |

`bmtp.ResetModuleRsp` is an **empty struct (size 0)** — the MCU acknowledges a
reset with `Type=0x01`, the echoed `Id`, `Command=0x000b`, and **empty `Data`**
(`Length = 0x0006`). There is no status byte in the response struct.

### Exact wire frames

Resetting **battery index 2** (`Module=0x01, Index=0x02`, request `Id=0x1234`):

```
00 00 01 08 00 34 12 0b 00 00 00 01 02 26
│  │  │  └──┘ └──┘ └──┘  │  │  └──┘ └──┘│
│  │  │    │     │    cmd=0x000b │  Data  └─ XOR of bytes[3..12] = 0x26
│  │  │    │     │               └─ Enc=0, CmdVer=0
│  │  │    │     └─ Id = 0x1234 (LE)
│  │  │    └─ Length = 8 (6 + 2 payload bytes)
│  │  └─ Platform = 0x01 (MCU)
│  └─ Type = 0x00 (request)
└─ ProtocolVersion = 0x00
```

Other verified examples (captured from the vendor app in `/sandbox/fake_mcu.log`):

| Vendor cloud command | JSON body | `Data` | Full request frame | Expected response |
|---|---|---|---|---|
| `reset_module` | `{"type":1,"index":2}` | `01 02` | `00 00 01 08 00 f8 39 0b 00 00 00 01 02 c1` (`Id=0x39f8`) | `00 01 01 06 00 f8 39 0b 00 00 00 cc` |
| `reboot_batteries` | `{"bats":[2]}` | `01 02` | `00 00 01 08 00 1f 3a 0b 00 00 00 01 02 25` (`Id=0x3a1f`) | `00 01 01 06 00 1f 3a 0b 00 00 00 28` |
| `reset_mcu` | `{}` | `00 00` | `00 00 01 08 00 2c 3a 0b 00 00 00 00 00 15` (`Id=0x3a2c`) | `00 01 01 06 00 2c 3a 0b 00 00 00 1b` |

### Vendor command path (how the app reaches `0x000b`)

The reboot verbs are **`cloudr` (tower/e2e cloud router) commands**, **not MQTT**
(the MQTT dispatcher only registers FCR/mFRR schedule commands):

```
cloudr "reset_module" (func39, 0xd23318)     {"type":1,"index":2}
  └─ internal/modules.(*modules).Reset (0xcb0d70)
cloudr "reboot_batteries" (func45, 0xd221f4) {"bats":[2], "user_id":..., "source":...}
  └─ async func45.1 (0xd223c4): for bat in bats -> {Module:1, Index:bat}
cloudr "reset_mcu" (func46, 0xd21d30)        {}
  └─ async func46.1 (0xd21e98): {Module:0, Index:0}
        │
        ▼  bmtpsdk.Mcu.ResetModule(ctx, *bmtp.ResetModuleReq)   [itab slot 45]
  mcuplugins.mcuSdk (0xcdc870) → complexBmtpSdk (0xcd575c)
    → monitorGlobalErr (0xcd8c7c) → bmtpsdk.(*bmtpSdk).ResetModule (0x6075ec)
        │
        ▼  Command = 0x000b, SetRequestData(*bmtp.ResetModuleReq), SetResponseData(*bmtp.ResetModuleRsp)
  Bmtp UART frame on /dev/ttymxc2
```

Two important distinctions from earlier notes:
- `hermes.ResetModule` (`0x640048`, `hermes.Hermes` itab slot 102) is a
  **different** method that power-cycles a pack over CAN/BAK
  (`BatteryHub.RestartBattery`: off → 5 s → on → 7 s → hello). `cloudr`
  `reset_module` / `reboot_batteries` do **not** call it; they call
  `bmtpsdk.Mcu.ResetModule` (`0x000b`).
- `systemdelegate.(*restartCtrl).Restart` (`0xcfdd48`) restarts the **IoT
  module/application**, not a battery module.
- `reboot_batteries` with an empty or omitted `bats` list is a **no-op** in the
  vendor app (it does not mean "all batteries"). Only `Module=0` (MCU) and
  `Module=1` (battery pack) are constructed anywhere in the binary (verified by
  scanning all code references to `bmtp.ResetModuleReq` / `*bmtp.ResetModuleReq`).

### Implementation in `lce`

`lce` implements this as a gated one-shot operator command (never emitted in
the normal poll loop):

```sh
# Battery pack by 0-based Bmtp index (0, 1, 2 for CAN seats 1, 2, 3):
lce probe mcu-reset <INDEX> [--mcu-port /dev/ttymxc2] [--mcu-timeout-ms N]

# Housekeeping MCU itself ([0x00, 0x00]):
lce probe mcu-reset mcu [--mcu-port /dev/ttymxc2] [--mcu-timeout-ms N]
```

- **Protocol (`app/src/mcu_proto.rs`):** `CMD_RESET_MODULE = 0x000B`,
  `reset_module_payload(module, index)` (`[module, index]`),
  `Client::reset_module(module, index)` and `validate_reset_module_rsp`.
  `Client::reset_module` uses the single-outstanding-request `request` path,
  requires a `Type=0x01` response with matching `seq`, `platform == MCU` and
  `command == 0x000b`, and accepts an empty `ResetModuleRsp` payload (also
  tolerating a single `0x00` status byte, which the vendor's streaming
  `bmtp/encoding` decoder ignores). Any other non-empty payload is returned as
  an error.
- **UART ownership (`app/src/main.rs`):** `probe mcu-reset` refuses to run if
  the vendor app (`vendor_app_running()`) or `lce-driver.service`
  (`systemctl is-active`) is active, so the reset cannot interleave with a
  running `0x10xx` poll loop. Stop the owner first (`systemctl stop
  monitor-dog.service monitor.service` or `systemctl stop lce-driver.service`),
  run the reset, then start it again.
- **Index mapping:** `INDEX` is **0-based** (`BatteryHub.checkIfIndexOutOfBounds`
  requires `0 <= index < len(batteries)`; `0x1006 ReadBatteryInfoByIndex` uses
  the same index). A CAN seat `(1, S)` (`S = 1..3`) therefore maps to Bmtp
  battery index `S - 1`; the stuck-seat warning in `can_poll.rs` prints the
  exact `lce probe mcu-reset <S-1>` command.
- **Verification:** unit-tested (exact captured request/response frames plus a
  PTY end-to-end test) and run live on the ARM QEMU bench against
  `fake_mcu.py` (`probe mcu-reset 2` → `cmd=000b data=0102` → empty ACK, exit 0;
  `probe mcu-reset mcu` → `cmd=000b data=0000` → empty ACK, exit 0).
- **Live-hardware scope on PC1:** `0x000b` is part of the Bmtp `McuAddr`
  (`Version == 1` / HP5000 `BmtMcu`) path, not PC1's sidecar link. On PC1,
  `/dev/mcu1` is Din/LoRa (every write becomes a LoRa packet), and `lce` refuses
  Bmtp on that node (`is_mcu_driver_node`); Bmtp `McuAddr` on `/dev/ttymxc2` is
  not served on PC1 either (0 responses across 4800–460800 baud, and vendor
  `app` does not open it in `Version == 2` mode). The web UI's MCU card
  (`mcu_version`, `mcu_mode`, `con_power`) is **sysfs/Din**, not Bmtp, so it does
  not prove `0x000b` is reachable. On PC1 units use the non-Bmtp cabinet seat
  power-cycle in §8c instead. See `DRIVER_OPERATION.md` §"Why PC1 does not use
  Bmtp on UART3".
- Do not confuse `0x000b` with `0x0002 BatteryShipControl` (ship mode) or
  `0x0010 ResetInverter`.

Related commands in the same control class: `0x0010 ResetInverter`,
`0x0002 BatteryShipControl`. Battery firmware is pushed per-index by
`hermes.UpgradeBatteries(version, []index)` — there is no `bms` entry in the
cloud OTA catalogue, so module images are not delivered through that path.

## 8c. Non-Bmtp seat power-cycle (`lce probe can-reset`) — CAN type 2

The vendor app has a **second**, independent recovery path that does not use
the sidecar's Bmtp server at all:

```
hermes.ResetModule (0x640048, {Module:1, Index:seat-1})
  └─ BatteryHub.RestartBattery (0x5a3248):
       1. toggleBattery(index, false)   → seat OFF
       2. sleep 5 s
       3. toggleBattery(index, true)    → seat ON
       4. sleep 7 s
       5. helloAtBattery(index)         → poll pack basic info
            └─ cabinet.(*Cabinet).toggleBattery (0x5ea98c)
                 writes "Din" 00 0a 03 02 <a> <b> xor to /run/cabinet/<cab>/out
                      └─ /root/bin/cabinet: dinAppFrameReceiveProc (TLV 3)
                           └─ dinSetBatteryStatus (0x12316)
                                └─ dinCanPackingAndSend(type=2, dst=cab<<4, [a,b], 2)
```

Recovered from both the Go binary and `/root/bin/cabinet` (symbols intact):

- **Seat bitmask (`cabinet.init.0` map @ `0x1dd5e2c`):** key `0..7` →
  `0x80, 0x40, 0x20, 0x10, 0x08, 0x04, 0x02, 0x01` (`0x80 >> (seat - 1)` for
  1-based seats `1..8`).
- **Payload (`[a, b]`):** ON = `[mask, mask]`; OFF = `[0x00, mask]`. For
  cabinet 1 seat 2 (`mask = 0x40`): OFF = `[0x00, 0x40]`, ON = `[0x40, 0x40]`.
- **CAN frame:** `id = 0x8000_0000 | (2 << 25) | (1 << 24) | (1 << 16) |
  (0x00 << 8) | (cab << 4)` → **`0x85010010`** for cabinet 1, **DLC = 2**,
  data = `[a, b]`.
- **Reply:** the cabinet answers on CAN **type 2** from `src = cab << 4`
  (`0x85011000`), first data byte **`0x01` = OK** (`dinCanFrameAnalysisProc`
  case 2 → `dinCabinetBatteryReplyToApp` → Din TLV 3 → `checkResponse`).
  `canapp` forwards the cabinet MCU's reply payload verbatim; in the Go app,
  `Cabinet.toggleBattery` (`0x5ea98c`) returns **`"cabinet operation fail"`**
  for **any** first byte other than `0x01` (on both ON and OFF). Whether a
  cabinet MCU's `0x00` on OFF means "rejected / interlock" or is a state echo
  (`0` = off) is not defined in the userspace binaries.

`lce probe can-reset CAB SEAT [--can-iface can0]` (`app/src/can_poll.rs`)
speaks this CAN type-2 exchange directly on `can0` (no `canapp`/FIFO needed),
checks that `(CAB, SEAT)` answers type-5 discovery before sending OFF, always
sends ON after the 5 s off-window even if the OFF ACK was lost, probes `7C 01`
midway through the OFF window (`off_probe_reported` — `true` proves OFF did
not cut power; `false` is inconclusive on an already-silent stuck seat), waits
7 s while polling `7C 01`, and reports `off_ack`/`on_ack` (first byte),
`off_reply`/`on_reply` (full payload), `off_probe_reported`,
`reporting_after`, and `battery_after` as JSON (`Option<u8>` serializes `None`
as `null`, `Some(0)` as `0`). It requires `control.writes_enabled` (exits `2`
without sending on `--read-only` / writes disabled, and exits `1` if OFF did
not return `0x01`) and refuses to run while the vendor app,
`/root/bin/cabinet` (`canapp`), or `lce-driver.service` is active.

**What it does and does not guarantee:** this is purely a remote power-cycle
of one cabinet seat — there is no "unstick" register write in the vendor's
`RestartBattery`. It helps only if the stuck BMS reboots cleanly when its seat
power drops and resumes answering `7C 01`. On live hardware, cutting pack-side
power can leave pack contactors open until a physical power cycle, and packs
open their charge MOS on every power cycle (re-closed by the driver's
`7E D3 01 05` when writes are armed). Verified end-to-end in the QEMU emulator
against `fake_bms.py` with `BMS_STUCK_SEATS=1_2` (silent before, `off_ack=1`,
`on_ack=1`, `reporting_after=true` after).

**Live field result (reported for `lce` v0.29.1):** on a module stuck after an
interrupted vendor OTA (`off_reply=[00]`, `on_reply=[01]`), `can-reset` did
**not** revive the pack (`reporting_after=false`). The vendor's IoT-button
reset + app recommissioning (Ethernet) **did** revive all three packs, but its
CAN/MCU sequence was not captured — see `ISSUES.md` §3 for the full case and
the capture runbook for the next occurrence.

## 9. Discrepancies: our code vs. the binary

Frame-relevant:

| # | our code says | binary says | impact |
|---|---|---|---|
| 1 | file-top comment: frame starts with a 3-byte `00 00 01` **preamble**, *then* `ProtocolVersion` | there is no preamble; bytes 0–2 **are** `ProtocolVersion`, `Type`, `Platform` | comment only — `encode()` is already correct |
| 2 | `TYPE_ERROR = 0x02` is a wire value | wire `Type` ∈ {0,1} only; `2` is synthesised in RAM from an error header | we would never see `2`; `is_response()` still works |
| 3 | `decode()` requires `frame[0]==0 && frame[2]==1`, `Splitter` resyncs only on that pattern | vendor validates **nothing** but the XOR; `Platform` is even *overwritten* from an out-of-band header, defaulting to `1` (`readTowerHeaders` → `Headers.ShouldGet` @ `0x005f3c38`) | **could silently discard real replies** if the MCU answers with another platform byte |
| 4 | `decode()` rejects `Length < 6` | splitter accepts `Length >= 5` (`Length+5 >= 10`, `classifyFrame` @ `0xbc0cdc`) | harmless for real frames |
| 5 | `Length = 6 + data.len()`, total `Length + 6` | confirmed (`Length+5` inner frame + 1 XOR byte) | none — matches |
| 6 | XOR over `frame[3..len-1]`, appended last | confirmed, `xorsum` skip constant `= 3` | none — matches |
| 7 | commands `0x1000..0x1019` | confirmed for all of them; plus `0x0000`-class control and `0x2000`/`0x3000` | none for the read set |

Not framing, but they explain "no answer":

| # | our code | vendor | note |
|---|---|---|---|
| 8 | `mcu_port` default `/dev/mcu1`, `mcu_baud` default `115200` | Bmtp `McuAddr` (`--mcu` flag / `toml:"mcu"`, default `"/dev/ttymxc2"`), **only opened when `IotReader.Version() == 1`** (HP5000 `BmtMcu` feature or no CH9344 nodes such as the emulator). Baud is `"/dev/...:BAUD"` via `serudp.ParseAddr` (`0xd4592c`); without `:BAUD` `BaudRate=0` → `serial.buildOptions` default **57600** 8N1 (`0x4db7e0`, also in v2.36.8) — **not 9600** (`stty` on an unopened port shows kernel default 9600; emulator PTYs ignore baud). | on PC1 with CH9344 present `Version == 2`, so vendor `app` never opens `/dev/ttymxc2` for Bmtp (`BmtMcu` is HP5000-only; PC1 uses `Sidecar` = sysfs/Din + ymodem on UART2). Raw-byte probes on `/dev/ttymxc2` get **0 bytes at 4800–460800 baud** (and for read-only Din/CR-LF) — see `DRIVER_OPERATION.md` §"Why PC1 does not use Bmtp on UART3". `mcu_protocol` must stay **false** on PC1 live. |
| 9 | `SerialPort::open_mcu(path, baud)` — 8N1 assumed | `go.bug.st/serial` open, `setRawMode`, no parity/stop override observed in the bmtp path | parity/stop bits match if ours are 8N1 |

## 10. What our code should change

1. Fix the file-top comment in `mcu_proto.rs`: delete the "`00 00 01` preamble" claim; bytes
   0..2 are `ProtocolVersion`/`Type`/`Platform`. No code change needed for `encode()`.
2. Rename/redefine `TYPE_ERROR`: keep the constant for *in-memory* semantics if useful, but
   document that the wire never carries `0x02`; an error reply arrives as `Type == 1` (with the
   error text out-of-band, which we will not see on a bare UART — treat any type-1 reply with a
   malformed payload as an error).
3. Relax `decode()`/`Splitter` to match the vendor: accept any `frame[0]`/`frame[2]` (or at
   least don't *require* `frame[2] == 1`), and gate on the XOR only. This removes a silent
   drop path.
4. Keep `mcu_protocol` **`false`** on PC1 live. `/dev/mcu1` is the Din/LoRa sidecar node
   (`mcu_driver.ko` wraps writes as LoRa TX), and on PC1 `app` does not use Bmtp on
   `/dev/ttymxc2` either (`IotReader.Version() == 2` when CH9344 ports exist;
   `features.BmtMcu()` is HP5000-only). Where Bmtp `McuAddr` *is* used (`Version == 1`),
   its default baud without `:BAUD` is **57600**, and `/dev/mcu1` is never a Bmtp port.

## 11. Not determined (stated rather than guessed)

* **Whether the MCU firmware itself validates `ProtocolVersion`/`Platform`.** Only the app side
  is in this binary; no MCU firmware was available. The vendor app tolerates anything and
  repairs `Platform` to `1` when the header is missing.
* **`Id` constraints.** The client keys pending requests by `Id` (tower/client). No range,
  non-zero, or monotonicity requirement is visible in code; the capture shows a shared counter
  across commands (`0x15`, `0x17`). Whether *our* peer (the MCU) ignores some values is
  untestable statically.
* **Payload (`Data`) layouts** for each `*Rsp` struct — out of scope here (framing only). They
  are recoverable the same way (`ReadTotalBatteryInfoRsp` etc. are ordinary structs in the type
  metadata; the `len:`/`span:` tag pairs are already visible in `.rodata`, e.g.
  `struct { SpecsLength uint8 "len:\"n\""; SpecsData []uint8 "span:\"n\""; … }` at file
  `0x1098ed3`).
* **`Encryption != 0` modes.** The `bmtp.MessageEncryption` type exists but every observed
  frame (and every constructor) leaves it `0`; I did not reverse the encryption path.
* **The exact `len:`/`span:` implementation** in `bmtp/encoding.(*Encoder).autoLen`
  (`0x005f9c94`, 2772 bytes) was **not** disassembled instruction by instruction. The
  semantics above are read off the struct tags plus field order and are then *validated
  end-to-end* by the captured frame, which is stronger evidence than the code walk. `[INFERENCE]`
  for the mechanism, confirmed for the resulting bytes.
* `ReadOtaStatus`'s command byte was not pinned down (`0x11...` in a longer literal); it is not
  in the read poll set.
