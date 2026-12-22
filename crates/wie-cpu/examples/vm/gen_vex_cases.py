#!/usr/bin/env python3
"""Regenerate the translator oracle's VEX, x87 and rare-instruction cases."""
import os, pathlib, subprocess, re, tempfile

# Writes cases_vex.rs and cases_rare.rs beside this script; the assembler's scratch files go to a
# temporary directory. Needs the mingw-w64 binutils.
OUT = pathlib.Path(__file__).resolve().with_name("cases_vex.rs")
os.chdir(tempfile.mkdtemp())
lines=[]
def add(s): lines.append(s)

# three-operand lane ops: legal on xmm and ymm
arith_f = "vaddps vaddpd vsubps vsubpd vmulps vmulpd vdivps vdivpd vminps vminpd vmaxps vmaxpd vandps vandpd vandnps vandnpd vorps vorpd vxorps vxorpd vunpcklps vunpcklpd vunpckhps vunpckhpd".split()
arith_i = ("vpand vpandn vpor vpxor vpaddb vpaddw vpaddd vpaddq vpsubb vpsubw vpsubd vpsubq vpaddsb vpaddsw vpaddusb vpaddusw "
 "vpsubsb vpsubsw vpsubusb vpsubusw vpcmpeqb vpcmpeqw vpcmpeqd vpcmpgtb vpcmpgtw vpcmpgtd vpminub vpminuw vpminud vpminsb vpminsw vpminsd "
 "vpmaxub vpmaxuw vpmaxud vpmaxsb vpmaxsw vpmaxsd vpmullw vpmulld vpmulhw vpmulhuw vpmuludq vpmaddwd vpavgb vpavgw vpsadbw vpshufb "
 "vpunpcklbw vpunpcklwd vpunpckldq vpunpcklqdq vpunpckhbw vpunpckhwd vpunpckhdq vpunpckhqdq vpackssdw vpacksswb vpackusdw vpackuswb").split()
for m in arith_f+arith_i:
    for w,r,mem in (("x","xmm","[rsi+16]"),("y","ymm","[rsi+32]")):
        a=[f"{r}0",f"{r}1",f"{r}2"]
        add(f"{m} {r}0,{r}1,{r}2")
        add(f"{m} {r}0,{r}0,{r}1")
        add(f"{m} {r}0,{r}1,{r}0")
        add(f"{m} {r}3,{r}1,{mem}")
# scalar (xmm only)
for m in "vaddss vaddsd vsubss vsubsd vmulss vmulsd vdivss vdivsd vminss vminsd vmaxss vmaxsd vsqrtss vsqrtsd".split():
    add(f"{m} xmm0,xmm1,xmm2"); add(f"{m} xmm0,xmm0,xmm1"); add(f"{m} xmm0,xmm1,xmm0")
    mem = "[rsi+8]" if m.endswith("sd") else "[rsi+4]"
    add(f"{m} xmm3,xmm1,{mem}")
# two-operand
for m in "vsqrtps vsqrtpd vcvtdq2ps vcvtps2dq vcvttps2dq vpabsb vpabsw vpabsd".split():
    for r,mem in (("xmm","[rsi+16]"),("ymm","[rsi+32]")):
        add(f"{m} {r}0,{r}1"); add(f"{m} {r}3,{mem}")
# moves
for m in "vmovaps vmovups vmovapd vmovupd vmovdqa vmovdqu".split():
    for r,mem in (("xmm","[rsi+16]"),("ymm","[rsi+32]")):
        add(f"{m} {r}0,{r}1"); add(f"{m} {r}3,{mem}"); add(f"{m} {mem},{r}2")
for m in "vmovntps vmovntpd vmovntdq".split():
    for r,mem in (("xmm","[rsi+16]"),("ymm","[rsi+32]")): add(f"{m} {mem},{r}2")
add("vlddqu xmm3,[rsi+1]"); add("vlddqu ymm3,[rsi+1]")
# imm forms
for m,imm in (("vpshufd",0x1b),("vpshufd",0xe4),("vpshufhw",0x39),("vpshuflw",0x93)):
    for r,mem in (("xmm","[rsi+16]"),("ymm","[rsi+32]")):
        add(f"{m} {r}0,{r}1,{imm}"); add(f"{m} {r}3,{mem},{imm}")
for r,mem in (("xmm","[rsi+16]"),("ymm","[rsi+32]")):
    for imm in (0,5,0xaa):
        add(f"vshufps {r}0,{r}1,{r}2,{imm}"); add(f"vshufpd {r}0,{r}1,{r}2,{imm&3}")
    add(f"vpalignr {r}0,{r}1,{r}2,3"); add(f"vpalignr {r}0,{r}0,{r}1,9")
    add(f"vcmpps {r}0,{r}1,{r}2,1"); add(f"vcmppd {r}0,{r}1,{r}2,2")
    add(f"vroundps {r}0,{r}1,1"); add(f"vroundpd {r}0,{r}1,2")
    for m in "vpsllw vpslld vpsllq vpsrlw vpsrld vpsrlq vpsraw vpsrad".split():
        add(f"{m} {r}0,{r}1,3"); add(f"{m} {r}0,{r}0,7")
        add(f"{m} {r}0,{r}1,xmm1"); 
    add(f"vpslldq {r}0,{r}1,3"); add(f"vpsrldq {r}0,{r}1,5")
# xmm-only scalar moves and conversions
for l in """vmovss xmm0,xmm1,xmm2
vmovss xmm3,[rsi+4]
vmovss [rsi+4],xmm3
vmovsd xmm0,xmm1,xmm2
vmovsd xmm3,[rsi+8]
vmovsd [rsi+8],xmm3
vmovd xmm0,eax
vmovd eax,xmm1
vmovq xmm0,rax
vmovq rax,xmm1
vmovq xmm0,xmm1
vmovq xmm3,[rsi+8]
vmovq [rsi+8],xmm3
vcvtss2sd xmm0,xmm1,xmm2
vcvtsd2ss xmm0,xmm1,xmm2
vcvtsi2sd xmm0,xmm1,eax
vcvtsi2sd xmm0,xmm1,rax
vcvtsi2ss xmm0,xmm1,eax
vcvttsd2si eax,xmm1
vcvttsd2si rax,xmm1
vcvttss2si eax,xmm1
vucomisd xmm0,xmm1
vucomiss xmm0,xmm1
vcomisd xmm0,xmm1
vcomiss xmm0,xmm1
vpmovmskb eax,xmm1
vmovmskps eax,xmm1
vmovmskpd eax,xmm1
vmovhlps xmm0,xmm1,xmm2
vmovlhps xmm0,xmm1,xmm2
vmovlps xmm0,xmm1,[rsi+8]
vmovhps xmm0,xmm1,[rsi+8]
vmovlps [rsi+8],xmm2
vmovhps [rsi+8],xmm2
vpinsrw xmm0,xmm1,eax,3
vpextrw eax,xmm1,2
vpinsrd xmm0,xmm1,eax,1
vpextrd eax,xmm1,3
vzeroupper""".split("\n"): add(l)


for op in ("vfmadd","vfmsub","vfnmadd","vfnmsub"):
    for o in ("132","213","231"):
        for sfx,mem in (("ss","[rsi+4]"),("sd","[rsi+8]")):
            add(f"{op}{o}{sfx} xmm0,xmm1,xmm2"); add(f"{op}{o}{sfx} xmm0,xmm0,xmm1"); add(f"{op}{o}{sfx} xmm0,xmm1,xmm0"); add(f"{op}{o}{sfx} xmm3,xmm1,{mem}")
        for sfx in ("ps","pd"):
            for r,mem in (("xmm","[rsi+16]"),("ymm","[rsi+32]")):
                add(f"{op}{o}{sfx} {r}0,{r}1,{r}2"); add(f"{op}{o}{sfx} {r}0,{r}0,{r}1"); add(f"{op}{o}{sfx} {r}0,{r}1,{r}0"); add(f"{op}{o}{sfx} {r}3,{r}1,{mem}")
for m in ("vinsertf128","vinserti128"):
    for imm in (0,1):
        add(f"{m} ymm0,ymm1,xmm2,{imm}"); add(f"{m} ymm0,ymm1,xmm0,{imm}"); add(f"{m} ymm0,ymm0,xmm1,{imm}"); add(f"{m} ymm3,ymm1,[rsi+16],{imm}")
for m in ("vextractf128","vextracti128"):
    for imm in (0,1):
        add(f"{m} xmm0,ymm1,{imm}"); add(f"{m} xmm1,ymm1,{imm}"); add(f"{m} [rsi+16],ymm2,{imm}")
for m,mem in (("vbroadcastss","[rsi+4]"),("vpbroadcastb","[rsi+1]"),("vpbroadcastw","[rsi+2]"),("vpbroadcastd","[rsi+4]"),("vpbroadcastq","[rsi+8]")):
    for r in ("xmm","ymm"):
        add(f"{m} {r}0,xmm1"); add(f"{m} {r}1,xmm1"); add(f"{m} {r}3,{mem}")
add("vbroadcastsd ymm0,xmm1"); add("vbroadcastsd ymm3,[rsi+8]"); add("vbroadcastf128 ymm3,[rsi+16]"); add("vbroadcasti128 ymm3,[rsi+16]")
add("vpmovmskb eax,ymm1"); add("vpmovmskb ecx,ymm0")
for p in ("pcmpistri","vpcmpistri"):
    for imm in (0x0c,0x0e):
        add(f"{p} xmm1,xmm2,{imm}"); add(f"{p} xmm2,xmm1,{imm}"); add(f"{p} xmm0,xmm0,{imm}"); add(f"{p} xmm1,[rsi+16],{imm}")


for m,mem in (("vcvtps2pd","[rsi+8]"),("vcvtdq2pd","[rsi+8]"),("vcvtpd2ps","XMMWORD PTR [rsi+16]"),("vcvtpd2dq","XMMWORD PTR [rsi+16]"),("vcvttpd2dq","XMMWORD PTR [rsi+16]"),("vmovddup","[rsi+8]"),("vmovshdup","[rsi+16]"),("vmovsldup","[rsi+16]")):
    add(f"{m} xmm0,xmm1"); add(f"{m} xmm3,{mem}")
for imm in (0,1,2,3):
    add(f"vroundss xmm0,xmm1,xmm2,{imm}"); add(f"vroundsd xmm0,xmm1,xmm2,{imm}"); add(f"vroundsd xmm0,xmm1,xmm0,{imm}"); add(f"vroundps xmm0,xmm1,{imm}"); add(f"vroundpd xmm0,xmm1,{imm}")
for imm in range(8):
    add(f"vcmpsd xmm0,xmm1,xmm2,{imm}"); add(f"vcmpss xmm0,xmm1,xmm2,{imm}")
add("vcvtss2si rax,xmm1"); add("vcvtsd2si eax,xmm1"); add("vcvtsd2si rax,xmm1"); add("vcvtsi2ss xmm0,xmm1,rax")
add("vcvtss2sd xmm3,xmm1,[rsi+4]"); add("vcvtsd2ss xmm3,xmm1,[rsi+8]")
add("vucomisd xmm1,[rsi+8]"); add("vucomiss xmm1,[rsi+4]")
for m in "vpcmpeqq vpcmpgtq vpmuldq".split():
    for r in ("xmm","ymm"):
        add(f"{m} {r}0,{r}1,{r}2"); add(f"{m} {r}0,{r}1,{r}0")
for m in "vpmovzxbw vpmovzxbd vpmovzxbq vpmovzxwd vpmovzxwq vpmovzxdq vpmovsxbw vpmovsxbd vpmovsxbq vpmovsxwd vpmovsxwq vpmovsxdq".split():
    add(f"{m} xmm0,xmm1"); add(f"{m} xmm1,xmm1")
add("vptest xmm0,xmm1"); add("vptest xmm1,[rsi+16]")
for imm in (0x00,0x5a,0xff):
    add(f"vpblendw xmm0,xmm1,xmm2,{imm}"); add(f"vblendps xmm0,xmm1,xmm0,{imm&15}"); add(f"vblendpd xmm0,xmm1,xmm2,{imm&3}")
add("vpinsrb xmm0,xmm1,eax,5"); add("vpinsrq xmm0,xmm1,rax,1"); add("vpextrb eax,xmm1,9"); add("vpextrq rax,xmm1,1")

add("cvtsi2ss xmm0,rax"); add("cvtsi2ss xmm1,QWORD PTR [rsi+8]"); add("vcvtsi2ss xmm0,xmm1,QWORD PTR [rsi+8]")

for m in "vpsllvd vpsllvq vpsrlvd vpsrlvq vpsravd".split():
    for r,mem in (("xmm","[rsi+16]"),("ymm","[rsi+32]")):
        add(f"{m} {r}0,{r}1,{r}2"); add(f"{m} {r}0,{r}0,{r}1"); add(f"{m} {r}0,{r}1,{r}0"); add(f"{m} {r}3,{r}1,{mem}")
for m,mem in (("vblendvps",1),("vblendvpd",1),("vpblendvb",1)):
    for r,sz in (("xmm",16),("ymm",32)):
        add(f"{m} {r}0,{r}1,{r}2,{r}3"); add(f"{m} {r}0,{r}0,{r}1,{r}2"); add(f"{m} {r}0,{r}1,{r}0,{r}2"); add(f"{m} {r}0,{r}1,{r}2,{r}0"); add(f"{m} {r}9,{r}7,{r}6,{r}2"); add(f"{m} {r}3,{r}1,[rsi+{sz}],{r}2")
for p in ("pcmpistri","vpcmpistri"):
    for imm in (0x40,0x42,0x41,0x43,0x15):
        add(f"{p} xmm1,xmm2,{imm}"); add(f"{p} xmm2,xmm1,{imm}"); add(f"{p} xmm0,xmm0,{imm}"); add(f"{p} xmm1,[rsi+16],{imm}")

# SSE3 and SSSE3 lane ops, legacy and VEX.
for m in "addsubps addsubpd haddps haddpd hsubps hsubpd phaddw phaddd phaddsw phsubw phsubd phsubsw psignb psignw psignd pmaddubsw pmulhrsw".split():
    add(f"{m} xmm0,xmm1"); add(f"{m} xmm0,xmm0"); add(f"{m} xmm3,[rsi+16]")
    for r,mem in (("xmm","[rsi+16]"),("ymm","[rsi+32]")):
        add(f"v{m} {r}0,{r}1,{r}2"); add(f"v{m} {r}0,{r}0,{r}1"); add(f"v{m} {r}0,{r}1,{r}0"); add(f"v{m} {r}3,{r}1,{mem}")
for imm in (0x00,0x5a,0xd6):
    add(f"vinsertps xmm0,xmm1,xmm2,{imm}"); add(f"vinsertps xmm0,xmm1,xmm0,{imm}"); add(f"vinsertps xmm3,xmm1,[rsi+4],{imm}")
add("vextractps eax,xmm1,2"); add("vextractps [rsi+4],xmm1,3")
for m in "vaesenc vaesenclast vaesdec vaesdeclast".split():
    add(f"{m} xmm0,xmm1,xmm2"); add(f"{m} xmm0,xmm1,xmm0"); add(f"{m} xmm3,xmm1,[rsi+16]")
add("vaesimc xmm0,xmm1")

# Packed doubles narrowed to half the width, from 32 bytes.
for m in "vcvtpd2ps vcvtpd2dq vcvttpd2dq".split():
    add(f"{m} xmm3,ymm1"); add(f"{m} xmm1,ymm1"); add(f"{m} xmm3,YMMWORD PTR [rsi+32]")
    add(f"{m} xmm3,XMMWORD PTR [rsi+16]")

# Masked moves, both directions, with the memory operand off its alignment too.
for m in "vmaskmovps vmaskmovpd vpmaskmovd vpmaskmovq".split():
    for r,sz in (("xmm",16),("ymm",32)):
        add(f"{m} {r}0,{r}1,[rsi+{sz}]"); add(f"{m} {r}1,{r}1,[rsi+{sz}]"); add(f"{m} {r}9,{r}2,[rsi+{sz+4}]")
        add(f"{m} [rsi+{sz}],{r}1,{r}2"); add(f"{m} [rsi+{sz}],{r}1,{r}1"); add(f"{m} [rsi+{sz+4}],{r}9,{r}0")

open("t.s","w").write(".intel_syntax noprefix\n"+"\n".join(lines)+"\n")
subprocess.check_call(["x86_64-w64-mingw32-as","t.s","-o","t.o"])
out=subprocess.check_output(["x86_64-w64-mingw32-objdump","-d","-M","intel","t.o"]).decode()
res=[]
for l in out.splitlines():
    m=re.match(r"\s*[0-9a-f]+:\t((?:[0-9a-f]{2} )+)\s*(.*)",l)
    if m: res.append((m.group(1).split(), m.group(2).strip()))
# continuation lines (long encodings) have no mnemonic; merge
merged=[]
for b,t in res:
    if t=="" and merged: merged[-1][0]+=b
    else: merged.append([b,t])
assert all(t=="nop" for _,t in merged[len(lines):]); merged=merged[:len(lines)]
assert len(merged)==len(lines)
with open("cases_vex.rs","w") as f:
    f.write("//! Generated by `gen_vex_cases.py`; edit that, not this file.\n//!\n//! VEX cases: each form on `xmm` and (lane-wise ones) `ymm`, with the destination\n//! equal to each source and with memory operands. Encodings from the mingw assembler.\n\nuse crate::cases::ALL;\n\n")
    f.write("pub(crate) const VEX_CASES: &[(&str, &[u8], u64)] = &[\n")
    for src,(b,t) in zip(lines,merged):
        name=src.replace(",",",")
        f.write('    ("%s", &[%s], ALL),\n'%(name,", ".join("0x"+x for x in b)))
    f.write("];\n")
print(len(lines),"cases")

# x87: several instructions a case, so each is assembled on its own.
Q="QWORD PTR "
def seq(name, body):
    open("s.s","w").write(".intel_syntax noprefix\n"+"\n".join(body)+"\n")
    subprocess.check_call(["x86_64-w64-mingw32-as","s.s","-o","s.o"])
    subprocess.check_call(["x86_64-w64-mingw32-objcopy","-O","binary","-j",".text","s.o","s.bin"])
    b=open("s.bin","rb").read()
    while b.endswith(b"\x90"): b=b[:-1]
    return '    ("fld x87 %s", &[%s], ALL),\n'%(name,", ".join("0x%02x"%x for x in b))
# The conditions only: the interpreter does not track raised exceptions.
out=["fnstsw ax","and ax,0x4700","mov [rsi+40],ax"]
two=["fninit",f"fld {Q}[rsi+8]",f"fld {Q}[rsi]"]
pop=[f"fstp {Q}[rsi+16]",f"fstp {Q}[rsi+24]"]
x=[]
exp_from_eax=["and eax,0x1fff","sub eax,0x1000","mov [rsi+48],eax"]
for op in ("fscale","fprem","fprem1"):
    x.append(seq(op,two+[op]+out+pop))
x.append(seq("fscale int exponent",exp_from_eax+["fninit","fild DWORD PTR [rsi+48]",f"fld {Q}[rsi]","fscale"]+out+pop))
x.append(seq("fscale denormal",["mov [rsi+56],ecx","mov DWORD PTR [rsi+60],0"]+exp_from_eax+["fninit","fild DWORD PTR [rsi+48]",f"fld {Q}[rsi+56]","fscale"]+out+pop))
inf=["fldz","fld1","fdivrp st(1),st"]
inf=["fld1","fldz","fdivp st(1),st"]
for label,make in (("inf",inf),("minus inf",inf+["fchs"]),("zero",["fldz"]),("number",[f"fld {Q}[rsi+8]"])):
    for label2,val in (("zero",["fldz"]),("inf",inf),("number",[f"fld {Q}[rsi]"])):
        for op in ("fscale","fprem","fprem1"):
            x.append(seq(f"{op} {label2} by {label}",["fninit"]+make+val+[op]+out+pop))
for label,val in (("number",[f"fld {Q}[rsi]"]),("zero",["fldz"]),("minus zero",["fldz","fchs"]),("inf",inf),("minus inf",inf+["fchs"]),("denormal",["mov [rsi+56],ecx","mov DWORD PTR [rsi+60],0",f"fld {Q}[rsi+56]"]),("nan",["mov DWORD PTR [rsi+60],0x7ff80000","mov [rsi+56],ecx",f"fld {Q}[rsi+56]"])):
    x.append(seq(f"fxam {label}",["fninit"]+val+["fxam"]+out+[f"fstp {Q}[rsi+16]"]))
for cc in ("fcmovb","fcmove","fcmovbe","fcmovnb","fcmovne","fcmovnbe"):
    x.append(seq(cc,two+["cmp rax,rcx",f"{cc} st,st(1)"]+pop))
# The transcendentals: operands from the buffer, from raw register bits, and
# with the exponent forced into the ranges that matter.
def from_bits(reg, slot, exponent=None):
    body=[]
    if exponent is not None:
        body+=["mov rdx,0x800fffffffffffff",f"and {reg},rdx",f"mov rdx,0x{exponent:03x}0000000000000",f"or {reg},rdx"]
    return body+[f"mov [rsi+{slot}],{reg}",f"fld {Q}[rsi+{slot}]"]
specials={"zero":["fldz"],"minus zero":["fldz","fchs"],"inf":inf,"minus inf":inf+["fchs"],"one":["fld1"],"minus one":["fld1","fchs"],
    "denormal":["mov [rsi+56],ecx","mov DWORD PTR [rsi+60],0",f"fld {Q}[rsi+56]"],
    "nan":["mov DWORD PTR [rsi+60],0x7ff80000","mov [rsi+56],ecx",f"fld {Q}[rsi+56]"],
    "signalling nan":["mov DWORD PTR [rsi+60],0xfff00000","mov DWORD PTR [rsi+56],1",f"fld {Q}[rsi+56]"],
    "number":[f"fld {Q}[rsi]"]}
keep=[f"fstp {Q}[rsi+16]"]
for op in ("fsin","fcos","f2xm1"):
    x.append(seq(op,["fninit",f"fld {Q}[rsi]",op]+out+keep))
    x.append(seq(f"{op} bits",["fninit"]+from_bits("rax",56)+[op]+out+keep))
    for e in (0x3c0,0x3fc,0x3fe,0x400,0x408,0x420,0x43d,0x43e):
        x.append(seq(f"{op} exponent {e:x}",["fninit"]+from_bits("rax",56,e)+[op]+out+keep))
    for label,val in specials.items():
        x.append(seq(f"{op} {label}",["fninit"]+val+[op]+out+keep))
for op in ("fyl2x","fyl2xp1"):
    x.append(seq(op,two+[op]+out+keep))
    x.append(seq(f"{op} bits",["fninit"]+from_bits("rcx",48)+from_bits("rax",56)+[op]+out+keep))
    for e in (0x001,0x3c0,0x3fc,0x3fd,0x3fe,0x3ff,0x410):
        x.append(seq(f"{op} exponent {e:x}",["fninit",f"fld {Q}[rsi+8]","and rax,0x7fffffff","shl rax,16"]+from_bits("rax",56,e)+[op]+out+keep))
    for label,y in specials.items():
        for label2,val in specials.items():
            x.append(seq(f"{op} {label2} times {label}",["fninit"]+y+val+[op]+out+keep))
# MMX, which shares its storage with the x87 stack.
show=["movq [rsi+16],mm0","movq [rsi+24],mm1","emms"]+out
load=["fninit","movq mm0,QWORD PTR [rsi]","movq mm1,QWORD PTR [rsi+8]"]
for label,body in (("movd from register",["movd mm0,eax"]),("movd from memory",["movd mm1,DWORD PTR [rsi+4]"]),
    ("movd to register",["movd ecx,mm1"]),("movd to memory",["movd DWORD PTR [rsi+32],mm1"]),
    ("movq between",["movq mm0,mm1"]),("movq from register",["movq mm1,rax"]),("movq to register",["movq rcx,mm1"]),
    ("movq unaligned",["movq mm0,QWORD PTR [rsi+3]","movq QWORD PTR [rsi+35],mm0"]),
    ("punpckhdq",["punpckhdq mm0,mm1"]),("punpckhdq itself",["punpckhdq mm0,mm0"]),("punpckhdq memory",["punpckhdq mm1,QWORD PTR [rsi+32]"]),
    ("femms",["femms"]),("emms",["emms"])):
    x.append(seq(f"mmx {label}",load+body+out+show))
# `lods` with each override; `gs` and `fs` add a base, here the data page.
for prefix,offset in (("0x65",True),("0x64",True),("0x36",False),("0x2e",False)):
    for label,op in (("lodsb",".byte {p},0xac"),("lodsd",".byte {p},0xad"),("lodsq",".byte {p},0x48,0xad"),("rep lodsd",".byte {p},0xf3,0xad")):
        body=["and ecx,7"]+(["and esi,0x3f"] if offset else [])+[op.format(p=prefix)]
        x.append(seq(f"{label} prefix {prefix}",body))
t=open("cases_vex.rs").read().rstrip()
assert t.endswith("];")
open("cases_vex.rs","w").write(t[:-2]+"".join(x)+"];\n")
print(len(x),"x87 cases")
OUT.write_text(open("cases_vex.rs").read())
subprocess.check_call(["rustfmt","--edition","2024",str(OUT)])

# What compilers rarely emit. Assembled in one go: name, body, flags to compare.
rare=[]
NO_FLAGS,ALL,NO_OF="0","ALL","ALL & !(1 << 28)"
def case(name, body, flags=NO_FLAGS): rare.append((name,body,flags))
both=[f"fstp {Q}[rsi+16]",f"fstp {Q}[rsi+24]"]
def pair(e1, e2): return ["fninit"]+from_bits("rcx",48,e2)+from_bits("rax",56,e1)
for op in ("fprem","fprem1"):
    for e1,e2 in ((0x400,0x3ff),(0x410,0x3ff),(0x432,0x3ff),(0x7fe,1),(0x3fe,0x3ff),(0x3fd,0x3ff),(0x3ff,0x3ff),(0,0),(0,1),(1,0),(1,1),(2,1),(0x7ff,0x3ff),(0x3ff,0x7ff)):
        case(f"fld x87 {op} exponents {e1:x} {e2:x}",pair(e1,e2)+[op]+out+both)
    case(f"fld x87 {op} integers",["fninit","and eax,63","and ecx,15","mov [rsi+48],eax","mov [rsi+52],ecx","fild DWORD PTR [rsi+52]","fild DWORD PTR [rsi+48]",op]+out+both)
for op in ("fptan","fsincos"):
    case(f"fld x87 {op}",["fninit","fldz",f"fld {Q}[rsi]",op]+out+both)
    for e in (0x3c0,0x3fc,0x3fe,0x400,0x408,0x420,0x43d,0x43e):
        case(f"fld x87 {op} exponent {e:x}",["fninit","fldz"]+from_bits("rax",56,e)+[op]+out+both)
for op in ("fptan","fsincos","fxtract"):
    for label,val in specials.items():
        case(f"fld x87 {op} {label}",["fninit","fldz"]+val+[op]+out+both)
case("fld x87 fxtract bits",["fninit"]+from_bits("rax",56)+["fxtract"]+both)
for label,val in specials.items():
    case(f"fld x87 ftst {label}",["fninit"]+val+["ftst"]+out+keep)
    for label2,y in specials.items():
        case(f"fld x87 fpatan {label2} over {label}",["fninit"]+y+val+["fpatan"]+keep)
case("fld x87 fpatan bits",["fninit"]+from_bits("rcx",48)+from_bits("rax",56)+["fpatan"]+keep)
for e1,e2 in ((0x3ff,0x3ff),(0x400,0x3ff),(0x3fe,0x3ff),(0x7fe,0x7fe),(0,1),(0x3fc,0x3ff),(0x384,0x387),(0x77f,0x783)):
    case(f"fld x87 fpatan exponents {e1:x} {e2:x}",pair(e1,e2)+["fpatan"]+keep)
for cc in ("fcmovu","fcmovnu"):
    case(f"fld x87 {cc}",two+["cmp rax,rcx",f"{cc} st,st(1)"]+pop)
fill=["fninit"]+[f"fld {Q}[rsi+{8*i}]" for i in range(8)]
for op in ("fdecstp","fincstp","ffree st(2)","ffreep st(1)","fnop","fstpnce","fninit","fnclex"):
    code=[".byte 0xd9,0xda"] if op=="fstpnce" else [".byte 0xdf,0xc1"] if op.startswith("ffreep") else [op]
    # `ffree` and the pops empty registers that nothing may read after.
    case(f"fld x87 {op}",fill+code+[f"fstp {Q}[rsi+{0x40+8*i}]" for i in range(5)])
case("fld x87 fbld",["fninit",f"fld {Q}[rsi]","fbld TBYTE PTR [rsi+3]"]+both)
for e in (0,0x3fe,0x3ff,0x408,0x420,0x43a,0x43b,0x43c,0x7ff):
    case(f"fld x87 fbstp exponent {e:x}",["fninit"]+from_bits("rax",56,e)+["fbstp TBYTE PTR [rsi+16]"])
for control in (0x77f,0xb7f,0xf7f):
    case(f"fld x87 fbstp control {control:x}",["fninit",f"mov WORD PTR [rsi+40],{control}","fldcw [rsi+40]"]+from_bits("rax",56,0x401)+["fbstp TBYTE PTR [rsi+16]","fninit"])
# The state images. `fxrstor` first gives both engines the same whole state,
# and nothing after it raises an exception; the default rounding comes back
# last.
known=["fxrstor [rsi+0x800]"]
default=["fninit","mov DWORD PTR [rsi+0xf00],0x1f80","ldmxcsr [rsi+0xf00]"]
def state(name, body): case(f"fld state {name}",known+body+default)
state("fxsave",["fxsave [rsi+0x200]"]); state("fxsave64",["fxsave64 [rsi+0x200]"])
state("fnsave",["fnsave [rsi+0x201]"]); state("fnstenv",["fnstenv [rsi+0x201]","fnstcw [rsi+0x240]"])
state("frstor",["frstor [rsi+1]","fxsave [rsi+0x200]"]); state("fldenv",["fldenv [rsi+1]","fxsave [rsi+0x200]"])
state("fnclex",["fnclex","fnstsw [rsi+0x240]"]); state("fldcw",["fldcw [rsi+2]","fxsave [rsi+0x200]"])
state("stmxcsr",["ldmxcsr [rsi+4]","stmxcsr [rsi+0x240]"])
for op in ("xsave","xsaveopt"):
    for mask in range(8): state(f"{op} {mask}",[f"mov eax,{mask}","xor edx,edx",f"{op} [rsi+0x200]"])
for mask in range(8): state(f"xrstor {mask}",[f"mov eax,{mask}","xor edx,edx","xrstor [rsi]","fxsave [rsi+0x500]"])

# String instructions with 32-bit pointers and count, a segment, or the other
# repeat prefix. An `fs`/`gs` source is relative to the data page.
strings=[("movsb",[0xa4]),("movsw",[0x66,0xa5]),("movsd",[0xa5]),("movsq",[0x48,0xa5]),("stosb",[0xaa]),("stosd",[0xab]),("stosq",[0x48,0xab]),
    ("lodsw",[0x66,0xad]),("lodsq",[0x48,0xad]),("scasb",[0xae]),("scasd",[0xaf]),("cmpsb",[0xa6]),("cmpsw",[0x66,0xa7]),("cmpsq",[0x48,0xa7])]
for op,b in strings:
    flags=ALL if op[0] in "sc" and not op.startswith("sto") else NO_FLAGS
    for label,prefix in (("67",[0x67]),("fs",[0x64]),("gs",[0x65]),("67 gs",[0x67,0x65]),("es",[0x26]),("cs",[0x2e])):
        for rep,rb in (("",[]),("rep ",[0xf3]),("repne ",[0xf2])):
            for df in ([],["std"]):
                body=["and ecx,7"]
                if "s" == label[-1] and label not in ("es","cs"): body+=["and esi,0x3f","add esi,0x80"]
                body+=df+[".byte "+",".join(map(str,prefix+rb+b))]+["cld"]*len(df)
                # `rep` in the name keeps `rcx` small; the plain forms ignore it.
                case(f"{rep}{op} prefix {label}{' down' if df else ''}",body,flags)
    case(f"repne {op}",["and ecx,7",".byte "+",".join(map(str,[0xf2]+b))],flags)
case("rep movsb 67 high count",["bts rcx,40","and ecx,7","bts rcx,40",".byte 0x67,0xf3,0xa4"])
for body in ("lea ax,[rcx+rdx*2+5]","lea ax,[ecx+edx*4-9]","movnti [rsi+8],eax","movnti [rsi+8],rcx","clflush [rsi]","clflushopt [rsi]","clwb [rsi]",
    "movbe ax,[rsi+2]","movbe eax,[rsi+4]","movbe rax,[rsi+8]","movbe [rsi+2],ax","movbe [rsi+4],ecx","movbe [rsi+8],rdx","xchg ax,ax"):
    case(body,[body],ALL)
for op in ("shld","shrd"):
    for count in (0,1,5,15,16):
        case(f"{op} ax,cx,{count}",[f"{op} ax,cx,{count}"],ALL if count<2 else NO_OF)
        case(f"{op} WORD PTR [rsi+6],dx,{count}",[f"{op} WORD PTR [rsi+6],dx,{count}"],ALL if count<2 else NO_OF)
    case(f"{op} ax,dx,cl",["and ecx,15",f"{op} ax,dx,cl"],NO_OF)
case("xlatb",["mov rbx,rsi","xlatb"]); case("xlatb 67",["mov rbx,rsi","bts rbx,40",".byte 0x67,0xd7"])
case("xlatb gs",["mov ebx,0x90",".byte 0x65,0xd7"])
for level in (0,1,2,5,31):
    case(f"enter 24,{level}",["mov rdx,rsp","lea rbp,[rsi+0x400]",f"enter 24,{level}","mov r8,[rdx-8]","mov r9,[rdx-16]","mov r10,[rdx-24]","mov r11,[rdx-40]","mov r12,rsp","mov rsp,rdx"])
case("pushfw",["pushfw","pop ax"]) 
case("popfw",["and eax,0x8d5","push ax","popfw"],"ALL | PF_AF")

# The rest of MMX: register, itself, and memory at an odd address.
mm_show=["movq [rsi+16],mm0","movq [rsi+24],mm1","emms"]
def mmx(name, body): case(f"mmx {name}",load+body+mm_show)
for op in ("paddb paddw paddd paddq psubb psubw psubd psubq paddsb paddsw paddusb paddusw psubsb psubsw psubusb psubusw "
    "pcmpeqb pcmpeqw pcmpeqd pcmpgtb pcmpgtw pcmpgtd pand pandn por pxor pmullw pmulhw pmulhuw pmuludq pmaddwd pavgb pavgw pminub pmaxub pminsw pmaxsw psadbw "
    "punpcklbw punpcklwd punpckldq punpckhbw punpckhwd punpckhdq packsswb packssdw packuswb "
    "pshufb phaddw phaddd phaddsw phsubw phsubd phsubsw psignb psignw psignd pmaddubsw pmulhrsw pabsb pabsw pabsd").split():
    size="DWORD" if op.startswith("punpckl") else "QWORD"
    mmx(op,[f"{op} mm0,mm1"]); mmx(f"{op} itself",[f"{op} mm0,mm0"]); mmx(f"{op} memory",[f"{op} mm1,{size} PTR [rsi+33]"])
for op in "psllw pslld psllq psrlw psrld psrlq psraw psrad".split():
    for count in (0,3,15,16,33,64): mmx(f"{op} {count}",[f"{op} mm0,{count}"])
    mmx(f"{op} by register",["and eax,0x47","movd mm1,eax",f"{op} mm0,mm1"]); mmx(f"{op} by memory",[f"{op} mm0,QWORD PTR [rsi+33]"])
for imm in (0,0x1b,0xe4,0x93): mmx(f"pshufw {imm}",[f"pshufw mm0,mm1,{imm}"]); mmx(f"pshufw {imm} memory",[f"pshufw mm1,QWORD PTR [rsi+33],{imm}"])
for imm in (0,3,8,11,16,200): mmx(f"palignr {imm}",[f"palignr mm0,mm1,{imm}"]); mmx(f"palignr {imm} itself",[f"palignr mm0,mm0,{imm}"])
for imm in (0,1,3,6): mmx(f"pextrw {imm}",[f"pextrw eax,mm1,{imm}"]); mmx(f"pinsrw {imm}",[f"pinsrw mm0,ecx,{imm}"]); mmx(f"pinsrw {imm} memory",[f"pinsrw mm0,WORD PTR [rsi+33],{imm}"])
for body in ("pmovmskb eax,mm1","movq2dq xmm0,mm1","movdq2q mm0,xmm1","movntq QWORD PTR [rsi+40],mm1","cvtpi2ps xmm0,mm1","cvtpi2ps xmm0,QWORD PTR [rsi+8]","cvtpi2pd xmm0,mm1","cvtpi2pd xmm0,QWORD PTR [rsi+8]"):
    mmx(body,[body])
for op in ("cvtps2pi","cvttps2pi","cvtpd2pi","cvttpd2pi"):
    # Floats of a plausible size: raw bits are nearly always out of range.
    mem="[rsi+0x40]"
    for label,scale in (("small",[]),("raw",None)):
        if scale is None: body=[f"{op} mm0,xmm1",f"{op} mm1,{'XMMWORD' if 'pd' in op else 'QWORD'} PTR {mem}"]
        else: body=["cvtdq2pd xmm1,xmm1","divpd xmm1,[rsi+0x80]"] if "pd" in op else ["cvtdq2ps xmm1,xmm1","divps xmm1,[rsi+0x80]"]; body+= [f"{op} mm0,xmm1"]
        mmx(f"{op} {label}",body)
def masked(name, body): case(name,["and edi,0","mov rdi,rsi","add rdi,41"]+body)
masked("mmx maskmovq",load+["maskmovq mm0,mm1"]+mm_show); masked("maskmovdqu",["maskmovdqu xmm1,xmm2"]); masked("vmaskmovdqu",["vmaskmovdqu xmm2,xmm1"])
masked("maskmovdqu 67",["bts rdi,40",".byte 0x67","maskmovdqu xmm1,xmm2"])

# AVX, AVX2, SSE4 and SHA forms outside the lane-wise table above.
def lane(m, body=None, flags=NO_FLAGS): case(m,[m] if body is None else body,flags)
def three_way(m, regs=("xmm","ymm"), tail="", size=None):
    for r in regs:
        mem=f"[rsi+{33 if size is None else size}]"
        for ops in (f"{r}0,{r}1,{r}2",f"{r}0,{r}0,{r}1",f"{r}0,{r}1,{r}0",f"{r}9,{r}7,{r}9",f"{r}3,{r}1,{mem}"): lane(f"{m} {ops}{tail}")
for m in ("vpermd","vpermps"): three_way(m,("ymm",))
for m in ("vpermilps","vpermilpd"):
    three_way(m)
    for r in ("xmm","ymm"):
        for imm in (0,0x1b,0x4e,0xe5,5,10): lane(f"{m} {r}0,{r}1,{imm}"); lane(f"{m} {r}1,{r}1,{imm}"); lane(f"{m} {r}3,[rsi+33],{imm}")
for imm in (0,0x5a,0xa5,0xff,0x31):
    three_way("vpblendd",tail=f",{imm}"); three_way("vblendps",("ymm",),f",{imm}"); three_way("vblendpd",("ymm",),f",{imm&15}")
for imm in range(8,32):
    for m in ("vcmpps","vcmppd"): three_way(m,("xmm",) if imm%3 else ("ymm",),f",{imm}")
    lane(f"vcmpss xmm0,xmm1,xmm2,{imm}"); lane(f"vcmpsd xmm0,xmm1,xmm2,{imm}"); lane(f"vcmpss xmm3,xmm1,DWORD PTR [rsi+33],{imm}"); lane(f"vcmpsd xmm3,xmm1,QWORD PTR [rsi+33],{imm}")
for m in "vpsllw vpslld vpsllq vpsrlw vpsrld vpsrlq vpsraw vpsrad".split():
    lane(f"{m} ymm0,ymm1,XMMWORD PTR [rsi+33]"); lane(f"{m} ymm1,ymm1,XMMWORD PTR [rsi+33]")
    case(f"{m} ymm0,ymm1,small count in memory",["and eax,0x47","mov [rsi+0x40],rax",f"{m} ymm0,ymm1,XMMWORD PTR [rsi+0x40]"])
    # Past the lane width, with a low byte that is not.
    case(f"{m[1:]} xmm0 by a wide count",["and eax,0x707","movd xmm1,eax",f"{m[1:]} xmm0,xmm1"])
for m in ("vcvtps2pd","vcvtdq2pd"): lane(f"{m} ymm0,xmm1"); lane(f"{m} ymm1,xmm1"); lane(f"{m} ymm3,XMMWORD PTR [rsi+33]")
for r,x,mem in (("xmm","xmm","QWORD"),("ymm","xmm","XMMWORD")):
    lane(f"vcvtph2ps {r}0,{x}1"); lane(f"vcvtph2ps {r}1,{x}1"); lane(f"vcvtph2ps {r}3,{mem} PTR [rsi+33]")
    for imm in range(5):
        # Singles in the range of halves, and raw ones.
        body=[f"vcvtph2ps {r}1,{x}2",f"vmulps {r}1,{r}1,[rsi+0x80]",f"vcvtps2ph xmm0,{r}1,{imm}"]
        case(f"vcvtps2ph {r} {imm}",body); lane(f"vcvtps2ph xmm0,{r}1,{imm}"); lane(f"vcvtps2ph {mem} PTR [rsi+33],{r}2,{imm}")
for m in ("vmovmskps","vmovmskpd"): lane(f"{m} eax,ymm1"); lane(f"{m} ecx,ymm0")
for m in ("vtestps","vtestpd"):
    for r in ("xmm","ymm"): lane(f"{m} {r}0,{r}1",None,ALL); lane(f"{m} {r}1,{r}1",None,ALL); lane(f"{m} {r}1,[rsi+33]",None,ALL)
    lane(f"{m} ymm all signs",["vpcmpeqd ymm2,ymm2,ymm2",f"{m} ymm2,ymm1",f"{m} ymm1,ymm2"],ALL)
for m in ("vaesenc","vaesenclast","vaesdec","vaesdeclast"): three_way(m,("ymm",))
for r in ("xmm","ymm"):
    lane(f"vmovddup {r}0,{r}1"); lane(f"vmovddup {r}1,{r}1"); lane(f"vmovntdqa {r}3,[rsi+32]")
    for m in ("vrcpps","vrsqrtps"): lane(f"{m} {r}0,{r}1"); lane(f"{m} {r}3,[rsi+33]")
lane("vmovddup xmm3,QWORD PTR [rsi+33]"); lane("vmovddup ymm3,[rsi+33]"); lane("movntdqa xmm3,[rsi+32]")
for m in ("vrcpss","vrsqrtss"): lane(f"{m} xmm0,xmm1,xmm2"); lane(f"{m} xmm0,xmm1,xmm0"); lane(f"{m} xmm3,xmm1,DWORD PTR [rsi+33]")
for imm in (0xff,0x71,0x3c,0xf0,0x0f,0x95):
    three_way("vdpps",tail=f",{imm}"); three_way("vdppd",("xmm",),f",{imm}")
    for m in ("dpps","dppd"): lane(f"{m} xmm0,xmm1,{imm}"); lane(f"{m} xmm0,xmm0,{imm}"); lane(f"{m} xmm3,[rsi+32],{imm}")
for imm in (0,1,2,3,4,7,0x15,0x2a,0x3f):
    three_way("vmpsadbw",tail=f",{imm}"); lane(f"mpsadbw xmm0,xmm1,{imm}"); lane(f"mpsadbw xmm0,xmm0,{imm}"); lane(f"mpsadbw xmm3,[rsi+32],{imm}")
for m in ("phminposuw","vphminposuw"): lane(f"{m} xmm0,xmm1"); lane(f"{m} xmm1,xmm1"); lane(f"{m} xmm3,[rsi+32]")
case("phminposuw equal words",["pshuflw xmm1,xmm1,0","punpcklqdq xmm1,xmm1","phminposuw xmm0,xmm1"])
for m in ("vmovlpd","vmovhpd"): lane(f"{m} xmm0,xmm1,[rsi+33]"); lane(f"{m} [rsi+33],xmm2")
for imm in (0,0x1b,0xff):
    for m in ("vaeskeygenassist","aeskeygenassist"): lane(f"{m} xmm0,xmm1,{imm}"); lane(f"{m} xmm1,xmm1,{imm}"); lane(f"{m} xmm3,[rsi+32],{imm}")
lane("vzeroall"); case("vldmxcsr",["and eax,0xffc0","mov [rsi+32],eax","vldmxcsr [rsi+32]","vstmxcsr [rsi+40]","mov DWORD PTR [rsi+32],0x1f80","vldmxcsr [rsi+32]"])
for op in ("vfmaddsub","vfmsubadd"):
    for o in ("132","213","231"):
        for sfx in ("ps","pd"): three_way(f"{op}{o}{sfx}")
# Gathers: indices that stay in the buffer, and a mask with some signs set.
for m,index,elem in (("vpgatherdd",4,4),("vpgatherdq",4,8),("vpgatherqd",8,4),("vpgatherqq",8,8),("vgatherdps",4,4),("vgatherdpd",4,8),("vgatherqps",8,4),("vgatherqpd",8,8)):
    for w in (16,32):
        count=min(w//elem,w//index); dst="ymm" if count*elem>16 else "xmm"; idx="ymm" if count*index>16 else "xmm"
        shift="vpsrld ymm1,ymm1,24" if index==4 else "vpsrlq ymm1,ymm1,56"
        for scale in (1,2,4,8):
            case(f"{m} {w} scale {scale}",[shift,f"{m} {dst}0,[rsi+{idx}1*{scale}-7],{dst}2"])
        negative=["vpcmpeqd ymm3,ymm3,ymm3",("vpsubd" if index==4 else "vpsubq")+" ymm1,ymm3,ymm1"]
        case(f"{m} {w} negative",[shift]+negative+["lea rax,[rsi+0x200]",f"{m} {dst}0,[rax+{idx}1],{dst}2"])
        case(f"{m} {w} unread",[f"vpxor xmm2,xmm2,xmm2",f"{m} {dst}0,[rsi+{idx}1*8],{dst}2"])
# Every mode of the string compares. Bytes cut down to two bits make matches
# common; the implicit lengths come from the zeros among them.
few=["mov eax,0x03030303","movd xmm3,eax","pshufd xmm3,xmm3,0","pand xmm1,xmm3","pand xmm2,xmm3","mov eax,ecx","and eax,31","sub eax,12","and edx,31","sub edx,12"]
more=["movdqa xmm4,xmm1","psllw xmm4,8","por xmm1,xmm4"]
for m in ("pcmpistri","pcmpistrm","pcmpestri","pcmpestrm"):
    for imm in range(128): case(f"{m} few {imm:x}",few+[f"{m} xmm1,xmm2,{imm}"],"ALL | PF_AF")
    for imm in (0,0x40,0x0d,0x4d,0x1a,0x72): lane(f"{m} xmm1,[rsi+33],{imm}",None,ALL); lane(f"{m} xmm0,xmm1,{imm}",None,ALL); lane(f"v{m} xmm0,xmm1,{imm}",None,ALL); lane(f"v{m} xmm1,[rsi+33],{imm}",None,ALL)
for m in ("sha256rnds2","sha1nexte","sha1msg1","sha1msg2","sha256msg1","sha256msg2"): lane(f"{m} xmm1,xmm2"); lane(f"{m} xmm1,xmm1"); lane(f"{m} xmm3,[rsi+32]"); lane(f"{m} xmm0,xmm1"); lane(f"{m} xmm2,xmm0")
for imm in range(4): lane(f"sha1rnds4 xmm1,xmm2,{imm}"); lane(f"sha1rnds4 xmm1,xmm1,{imm}"); lane(f"sha1rnds4 xmm3,[rsi+32],{imm}")

open("r.s","w").write(".intel_syntax noprefix\n"+"".join(f"c{i}:\n"+"\n".join(b)+"\n" for i,(_,b,_) in enumerate(rare))+"last:\n")
subprocess.check_call(["x86_64-w64-mingw32-as","r.s","-o","r.o"])
subprocess.check_call(["x86_64-w64-mingw32-objcopy","-O","binary","-j",".text","r.o","r.bin"])
at={n:int(a,16) for a,_,n in (l.split() for l in subprocess.check_output(["x86_64-w64-mingw32-nm","r.o"]).decode().splitlines())}
code=open("r.bin","rb").read()
RARE=OUT.with_name("cases_rare.rs")
with open(RARE,"w") as f:
    f.write("//! Generated by `gen_vex_cases.py`; edit that, not this file.\n//!\n//! Instructions compilers rarely emit. Encodings from the mingw assembler.\n\nuse crate::cases::{ALL, PF_AF};\n\n")
    f.write("pub(crate) const RARE_CASES: &[(&str, &[u8], u64)] = &[\n")
    for i,(name,_,flags) in enumerate(rare):
        b=code[at[f"c{i}"]:at.get(f"c{i+1}",at["last"])]
        f.write('    ("%s", &[%s], %s),\n'%(name,", ".join("0x%02x"%x for x in b),flags))
    f.write("];\n")
subprocess.check_call(["rustfmt","--edition","2024",str(RARE)])
print(len(rare),"rare cases")
