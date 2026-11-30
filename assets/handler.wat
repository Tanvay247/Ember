(module
  (memory (export "memory") 1 2)
  (data (i32.const 0) "Hello from Ember no_std wasmi sandbox!")

  (func (export "add") (param $a i32) (param $b i32) (result i32)
    local.get $a
    local.get $b
    i32.add)

  (func (export "handle_request") (param $req_id i32) (result i32)
    local.get $req_id
    drop
    i32.const 38)

  (func (export "spin_forever") (result i32)
    (loop $forever
      br $forever)
    i32.const 0)
)
