;; The module of every object combd ships (../builtin.rs): it hands each
;; request to the host, with its process's config. `host.wasm` beside it is
;; this text's bytes, checked in so that a build needs no tools for them. A
;; test holds the two together, and makes it again:
;;   COMBD_WRITE_WASM=1 cargo test the_module_is_its_text
(module
  (import "combd" "builtin" (func $builtin (param i32 i32 i32 i32) (result i32)))
  (import "combd" "sql_read" (func $take (param i32)))
  ;; The config is at 0, its length first (`module` appends it), and at most
  ;; 1 MB. The request, then its answer, go after it.
  (memory (export "memory") 18)
  (func $room (param $len i32)
    (local $more i32)
    (local.set $more (i32.sub
      (i32.shr_u (i32.add (local.get $len) (i32.const 0x11ffff)) (i32.const 16))
      (memory.size)))
    (if (i32.gt_s (local.get $more) (i32.const 0))
      (then (if (i32.lt_s (memory.grow (local.get $more)) (i32.const 0)) (then unreachable)))))
  (func (export "alloc") (param $len i32) (result i32)
    (call $room (local.get $len))
    (i32.const 0x110000))
  (func (export "handle") (param $req i32) (param $len i32) (result i64)
    (local.set $len (call $builtin (i32.const 4) (i32.load (i32.const 0)) (local.get $req) (local.get $len)))
    (call $room (local.get $len))
    (call $take (i32.const 0x110000))
    (i64.or (i64.const 0x11000000000000) (i64.extend_i32_u (local.get $len)))))
