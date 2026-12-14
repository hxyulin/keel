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
