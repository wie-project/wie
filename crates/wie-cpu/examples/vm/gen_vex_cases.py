#!/usr/bin/env python3
"""Regenerate the translator oracle's VEX, pcmpistri and x87 cases."""
import os, pathlib, subprocess, re, tempfile

# Writes cases_vex.rs beside this script; the assembler's scratch files go to a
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
out=["fnstsw ax","mov [rsi+40],ax"]
two=["fninit",f"fld {Q}[rsi+8]",f"fld {Q}[rsi]"]
pop=[f"fstp {Q}[rsi+16]",f"fstp {Q}[rsi+24]"]
x=[]
exp_from_eax=["and eax,0x1fff","sub eax,0x1000","mov [rsi+48],eax"]
for op in ("fscale","fprem1"):
    x.append(seq(op,two+[op]+out+pop))
x.append(seq("fscale int exponent",exp_from_eax+["fninit","fild DWORD PTR [rsi+48]",f"fld {Q}[rsi]","fscale"]+out+pop))
x.append(seq("fscale denormal",["mov [rsi+56],ecx","mov DWORD PTR [rsi+60],0"]+exp_from_eax+["fninit","fild DWORD PTR [rsi+48]",f"fld {Q}[rsi+56]","fscale"]+out+pop))
inf=["fldz","fld1","fdivrp st(1),st"]
inf=["fld1","fldz","fdivp st(1),st"]
for label,make in (("inf",inf),("minus inf",inf+["fchs"]),("zero",["fldz"]),("number",[f"fld {Q}[rsi+8]"])):
    for label2,val in (("zero",["fldz"]),("inf",inf),("number",[f"fld {Q}[rsi]"])):
        for op in ("fscale","fprem1"):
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
