; Purpose-built CFG fixture, alongside unmodified compiler-emitted catches.ll.
target datalayout = "e-m:o-i64:64-i128:128-n32:64-S128-Fn32"
target triple = "arm64-apple-macosx14.0.0"
declare i32 @__gxx_personality_v0(...)
declare i32 @eh_throw(i32)
declare ptr @__cxa_begin_catch(ptr)
declare void @__cxa_end_catch()
define i32 @eh_edges(i32 %x, i32 %side) personality ptr @__gxx_personality_v0 {
entry:
  %cond = icmp ne i32 %side, 0
  br i1 %cond, label %a, label %b
a:
  %sa = xor i32 %x, 23
  %ra = invoke i32 @eh_throw(i32 %x) to label %normal unwind label %pad
b:
  %sb = xor i32 %x, 11
  %rb = invoke i32 @eh_throw(i32 %x) to label %normal unwind label %pad
normal:
  %r = phi i32 [ %ra, %a ], [ %rb, %b ]
  %base = phi i32 [ 23, %a ], [ 11, %b ]
  %sum = add i32 %r, %base
  ret i32 %sum
pad:
  %saved = phi i32 [ %sa, %a ], [ %sb, %b ]
  %lp = landingpad {ptr, i32} catch ptr null
  %ex = extractvalue {ptr, i32} %lp, 0
  %obj = call ptr @__cxa_begin_catch(ptr %ex)
  call void @__cxa_end_catch()
  %caught = add i32 %saved, 100
  ret i32 %caught
}

; Inlining and stack promotion across exception edges. The pad of @eh_count
; reads two locals as they were when its one invoke threw. @eh_step has two
; calls that can throw. Inlined at the invoke in @eh_loop, both unwind to its
; pad, which reads the same two locals.
declare void @eh_cleanup(i32)
define internal i32 @eh_step(i32 %acc, i32 %v) {
entry:
  %odd = and i32 %v, 1
  %c = icmp ne i32 %odd, 0
  br i1 %c, label %a, label %b
a:
  %ra = call i32 @eh_throw(i32 %v)
  %sa = add i32 %acc, %ra
  ret i32 %sa
b:
  %t = sub i32 %v, 3
  %rb = call i32 @eh_throw(i32 %t)
  %sb = xor i32 %acc, %rb
  ret i32 %sb
}
define i32 @eh_loop(i32 %x) personality ptr @__gxx_personality_v0 {
entry:
  %acc = alloca i32
  %i = alloca i32
  store i32 7, ptr %acc
  store i32 0, ptr %i
  br label %head
head:
  %iv = load i32, ptr %i
  %more = icmp slt i32 %iv, 4
  br i1 %more, label %body, label %done
body:
  %a0 = load i32, ptr %acc
  %v = add i32 %x, %iv
  %r = invoke i32 @eh_step(i32 %a0, i32 %v) to label %next unwind label %pad
next:
  store i32 %r, ptr %acc
  %i1 = add i32 %iv, 1
  store i32 %i1, ptr %i
  br label %head
done:
  %res = load i32, ptr %acc
  ret i32 %res
pad:
  %lp = landingpad {ptr, i32} catch ptr null
  %ex = extractvalue {ptr, i32} %lp, 0
  %obj = call ptr @__cxa_begin_catch(ptr %ex)
  call void @__cxa_end_catch()
  %pa = load i32, ptr %acc
  %pi = load i32, ptr %i
  %m = mul i32 %pi, 1000
  %s = add i32 %pa, %m
  %s2 = add i32 %s, 100000
  ret i32 %s2
}
define i32 @eh_count(i32 %x) personality ptr @__gxx_personality_v0 {
entry:
  %acc = alloca i32
  %i = alloca i32
  store i32 7, ptr %acc
  store i32 0, ptr %i
  br label %head
head:
  %iv = load i32, ptr %i
  %more = icmp slt i32 %iv, 4
  br i1 %more, label %body, label %done
body:
  %a0 = load i32, ptr %acc
  %v = add i32 %x, %iv
  %r = invoke i32 @eh_throw(i32 %v) to label %next unwind label %pad
next:
  %a1 = add i32 %a0, %r
  store i32 %a1, ptr %acc
  %i1 = add i32 %iv, 1
  store i32 %i1, ptr %i
  br label %head
done:
  %res = load i32, ptr %acc
  ret i32 %res
pad:
  %lp = landingpad {ptr, i32} catch ptr null
  %ex = extractvalue {ptr, i32} %lp, 0
  %obj = call ptr @__cxa_begin_catch(ptr %ex)
  call void @__cxa_end_catch()
  %pa = load i32, ptr %acc
  %pi = load i32, ptr %i
  %m = mul i32 %pi, 1000
  %s = add i32 %pa, %m
  %s2 = add i32 %s, 100000
  ret i32 %s2
}
; The plain call of @eh_step is not covered by the pad of the later invoke:
; inlined, its exceptions still leave @eh_pass.
define i32 @eh_pass(i32 %x) personality ptr @__gxx_personality_v0 {
entry:
  %a = call i32 @eh_step(i32 5, i32 %x)
  %b = invoke i32 @eh_throw(i32 %a) to label %ok unwind label %pad
ok:
  ret i32 %b
pad:
  %lp = landingpad {ptr, i32} catch ptr null
  %ex = extractvalue {ptr, i32} %lp, 0
  %obj = call ptr @__cxa_begin_catch(ptr %ex)
  call void @__cxa_end_catch()
  ret i32 -9
}
; @eh_guarded cleans up and resumes. Inlined at a plain call, the resumed
; exception leaves the caller: @eh_outer has no handler of its own, and the
; catch-all pad of @eh_mixed belongs to another invoke.
define internal i32 @eh_guarded(i32 %v) personality ptr @__gxx_personality_v0 {
entry:
  %r = invoke i32 @eh_throw(i32 %v) to label %ok unwind label %pad
ok:
  ret i32 %r
pad:
  %lp = landingpad {ptr, i32} cleanup
  call void @eh_cleanup(i32 %v)
  resume {ptr, i32} %lp
}
define i32 @eh_outer(i32 %x) {
entry:
  %a = call i32 @eh_guarded(i32 %x)
  %b = add i32 %a, 13
  ret i32 %b
}
define i32 @eh_mixed(i32 %x) personality ptr @__gxx_personality_v0 {
entry:
  %a = call i32 @eh_guarded(i32 %x)
  %b = invoke i32 @eh_throw(i32 1) to label %ok unwind label %pad
ok:
  %c = add i32 %a, %b
  ret i32 %c
pad:
  %lp = landingpad {ptr, i32} catch ptr null
  %ex = extractvalue {ptr, i32} %lp, 0
  %obj = call ptr @__cxa_begin_catch(ptr %ex)
  call void @__cxa_end_catch()
  ret i32 -5
}

; The invokes of @eh_nested only clean up, so its callees can bring their pads.
; The pad of @eh_guarded resumes at the pad of the site, and the one of
; @eh_replaced catches everything and throws again. @eh_cleanup sees the inner
; cleanup before the outer one, and the exception leaves @eh_nested.
declare void @__cxa_rethrow()
define internal i32 @eh_replaced(i32 %v) personality ptr @__gxx_personality_v0 {
entry:
  %r = invoke i32 @eh_throw(i32 %v) to label %ok unwind label %pad
ok:
  ret i32 %r
pad:
  %lp = landingpad {ptr, i32} catch ptr null
  %ex = extractvalue {ptr, i32} %lp, 0
  %obj = call ptr @__cxa_begin_catch(ptr %ex)
  call void @eh_cleanup(i32 %v)
  invoke void @__cxa_rethrow() to label %never unwind label %again
never:
  unreachable
again:
  %lp2 = landingpad {ptr, i32} cleanup
  call void @__cxa_end_catch()
  resume {ptr, i32} %lp2
}
define i32 @eh_nested(i32 %x) personality ptr @__gxx_personality_v0 {
entry:
  %a = invoke i32 @eh_guarded(i32 %x) to label %second unwind label %pad
second:
  %y = sub i32 %x, 7
  %b = invoke i32 @eh_replaced(i32 %y) to label %ok unwind label %pad
ok:
  %c = add i32 %a, %b
  ret i32 %c
pad:
  %own = phi i32 [ 5000, %entry ], [ %a, %second ]
  %lp = landingpad {ptr, i32} cleanup
  call void @eh_cleanup(i32 %own)
  resume {ptr, i32} %lp
}

; Promotion paths that need a real throw. In @eh_spin the invoke's block is
; its own normal destination, so both locals cross a split normal edge until
; the throw that ends the loop. The pad of @eh_retry stores to a local and
; enters the loop header again. In @eh_carry the first invoke's result is
; used in a loop header that a second invoke also enters.
define i32 @eh_spin(i32 %x) personality ptr @__gxx_personality_v0 {
entry:
  %n = alloca i32
  %sum = alloca i32
  store i32 0, ptr %n
  store i32 0, ptr %sum
  br label %body
body:
  %nv = load i32, ptr %n
  %sv = load i32, ptr %sum
  %n1 = add i32 %nv, 1
  store i32 %n1, ptr %n
  %p = mul i32 %nv, %x
  %s1 = add i32 %sv, %p
  store i32 %s1, ptr %sum
  %arg = sub i32 %x, %nv
  %r = invoke i32 @eh_throw(i32 %arg) to label %body unwind label %pad
pad:
  %lp = landingpad {ptr, i32} catch ptr null
  %ex = extractvalue {ptr, i32} %lp, 0
  %obj = call ptr @__cxa_begin_catch(ptr %ex)
  call void @__cxa_end_catch()
  %pn = load i32, ptr %n
  %ps = load i32, ptr %sum
  %m = mul i32 %pn, 100
  %s = add i32 %m, %ps
  ret i32 %s
}
define i32 @eh_retry(i32 %x) personality ptr @__gxx_personality_v0 {
entry:
  %acc = alloca i32
  %i = alloca i32
  store i32 7, ptr %acc
  store i32 0, ptr %i
  br label %head
head:
  %iv = load i32, ptr %i
  %more = icmp slt i32 %iv, 6
  br i1 %more, label %body, label %done
body:
  %a0 = load i32, ptr %acc
  %v = add i32 %x, %iv
  %i1 = add i32 %iv, 1
  store i32 %i1, ptr %i
  %a1 = add i32 %a0, %v
  store i32 %a1, ptr %acc
  %r = invoke i32 @eh_throw(i32 %v) to label %head unwind label %pad
done:
  %res = load i32, ptr %acc
  ret i32 %res
pad:
  %lp = landingpad {ptr, i32} catch ptr null
  %ex = extractvalue {ptr, i32} %lp, 0
  %obj = call ptr @__cxa_begin_catch(ptr %ex)
  call void @__cxa_end_catch()
  %pa = load i32, ptr %acc
  %pb = add i32 %pa, 1000
  store i32 %pb, ptr %acc
  %pi = load i32, ptr %i
  call void @eh_cleanup(i32 %pi)
  br label %head
}
define i32 @eh_carry(i32 %x) personality ptr @__gxx_personality_v0 {
entry:
  %n = alloca i32
  %sum = alloca i32
  store i32 0, ptr %n
  store i32 %x, ptr %sum
  %first = invoke i32 @eh_throw(i32 %x) to label %head unwind label %early
head:
  %nv = load i32, ptr %n
  %more = icmp slt i32 %nv, 3
  br i1 %more, label %body, label %done
body:
  %n1 = add i32 %nv, 1
  store i32 %n1, ptr %n
  %sv = load i32, ptr %sum
  %s1 = add i32 %sv, %first
  %s2 = add i32 %s1, %nv
  store i32 %s2, ptr %sum
  %t = sub i32 %first, 20
  %arg = add i32 %t, %nv
  %again = invoke i32 @eh_throw(i32 %arg) to label %head unwind label %late
done:
  %res = load i32, ptr %sum
  ret i32 %res
early:
  %lp0 = landingpad {ptr, i32} catch ptr null
  %ex0 = extractvalue {ptr, i32} %lp0, 0
  %obj0 = call ptr @__cxa_begin_catch(ptr %ex0)
  call void @__cxa_end_catch()
  ret i32 -1
late:
  %lp1 = landingpad {ptr, i32} catch ptr null
  %ex1 = extractvalue {ptr, i32} %lp1, 0
  %obj1 = call ptr @__cxa_begin_catch(ptr %ex1)
  call void @__cxa_end_catch()
  %ps = load i32, ptr %sum
  %pn = load i32, ptr %n
  %m = mul i32 %pn, 10000
  %s = add i32 %ps, %m
  %s3 = add i32 %s, 500
  ret i32 %s3
}
; @eh_pick tells an int from another exception by its selector. Its copy in
; @eh_select names the same type, whose position in the type table of
; @eh_select differs: the pad of @eh_select lists double first.
@_ZTIi = external constant ptr
@_ZTId = external constant ptr
declare i32 @llvm.eh.typeid.for.p0(ptr)
define internal i32 @eh_pick(i32 %v) personality ptr @__gxx_personality_v0 {
entry:
  %r = invoke i32 @eh_throw(i32 %v) to label %ok unwind label %pad
ok:
  ret i32 %r
pad:
  %lp = landingpad {ptr, i32} cleanup catch ptr @_ZTIi
  %ex = extractvalue {ptr, i32} %lp, 0
  %sel = extractvalue {ptr, i32} %lp, 1
  %tid = call i32 @llvm.eh.typeid.for.p0(ptr @_ZTIi)
  %is = icmp eq i32 %sel, %tid
  br i1 %is, label %caught, label %other
caught:
  %obj = call ptr @__cxa_begin_catch(ptr %ex)
  call void @__cxa_end_catch()
  ret i32 111
other:
  call void @eh_cleanup(i32 %v)
  resume {ptr, i32} %lp
}
define i32 @eh_select(i32 %x) personality ptr @__gxx_personality_v0 {
entry:
  %x1 = add i32 %x, 1
  %a = invoke i32 @eh_throw(i32 %x1) to label %ok unwind label %pad
ok:
  %b = call i32 @eh_pick(i32 %x)
  %c = add i32 %a, %b
  ret i32 %c
pad:
  %lp = landingpad {ptr, i32} catch ptr @_ZTId catch ptr @_ZTIi
  %ex = extractvalue {ptr, i32} %lp, 0
  %sel = extractvalue {ptr, i32} %lp, 1
  %tid = call i32 @llvm.eh.typeid.for.p0(ptr @_ZTId)
  %is = icmp eq i32 %sel, %tid
  %obj = call ptr @__cxa_begin_catch(ptr %ex)
  call void @__cxa_end_catch()
  %res = select i1 %is, i32 2222, i32 3333
  ret i32 %res
}
