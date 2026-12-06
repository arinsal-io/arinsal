%% Keep independent X roots and a Y alias of X0 live across test_heap. The requested
%% space exceeds the fresh process heap, so the very same instruction must collect.
{module,jit_register_roots}.
{exports,[{collect,7},{convert,6},{alloc,8}]}.
{attributes,[]}.
{labels,9}.

{function,collect,7,2}.
  {label,1}.
    {func_info,{atom,jit_register_roots},{atom,collect},7}.
  {label,2}.
    {test,is_tuple,{f,1},[{x,0}]}.
    {test,test_arity,{f,1},[{x,0},2]}.
    {allocate,2,7}.
    {move,{x,0},{y,0}}.
    {get_tuple_element,{y,0},0,{y,1}}.
    {test_heap,32768,7}.
    {get_tuple_element,{y,0},1,{x,7}}.
    {put_tuple2,{x,0},{list,[{x,0},{x,1},{x,2},{x,3},{x,4},{x,5},{x,6},{y,0},{y,1},{x,7}]}}.
    {deallocate,2}.
    return.

%% A boxed bignum takes the runtime conversion call. Keep X1..X5 live across it.
{function,convert,6,4}.
  {label,3}.
    {func_info,{atom,jit_register_roots},{atom,convert},6}.
  {label,4}.
    {fconv,{x,0},{fr,0}}.
    {test_heap,{alloc,[{words,7},{floats,1}]},6}.
    {fmove,{fr,0},{x,0}}.
    {put_tuple2,{x,0},{list,[{x,0},{x,1},{x,2},{x,3},{x,4},{x,5}]}}.
    return.

%% allocate_heap/3 and init_yregs/1 replaced allocate_heap_zero/3 in OTP 24.
%% Wait with the frame after sending the X roots. The VM test reads Y0..Y3 from c_p->stop.
{function,alloc,8,6}.
  {label,5}.
    {func_info,{atom,jit_register_roots},{atom,alloc},8}.
  {label,6}.
    {allocate_heap,4,32768,8}.
    {init_yregs,{list,[{y,0},{y,1},{y,2},{y,3}]}}.
    {put_tuple2,{x,1},{list,[{x,1},{x,2},{x,3},{x,4},{x,5},{x,6},{x,7}]}}.
    {put_tuple2,{x,1},{list,[{atom,roots},{x,1}]}}.
    send.
  {label,7}.
    {loop_rec,{f,8},{x,0}}.
    remove_message.
    {deallocate,4}.
    return.
  {label,8}.
    {wait,{f,7}}.
