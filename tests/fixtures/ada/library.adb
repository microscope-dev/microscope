--  Calls into the Ada library, which calls back at each `INTO` line.
with Ada.Containers.Ordered_Maps;
with Ada.Containers.Vectors;
with Ada.Strings.Fixed;
with Ada.Text_IO;

procedure Library is
   type Point is record
      X : Integer;
   end record;

   function "<" (A, B : Point) return Boolean is
   begin
      return A.X < B.X; --  INTO: operator
   end "<";

   function Descending (A, B : Integer) return Boolean is
   begin
      return A > B; --  INTO: comparison
   end Descending;

   package Numbers is new Ada.Containers.Vectors (Natural, Integer);
   package Sorting is new Numbers.Generic_Sorting (Descending);
   package Names is new Ada.Containers.Ordered_Maps (Point, Integer);

   Values : Numbers.Vector;
   Known  : Names.Map;

   procedure Show (Position : Numbers.Cursor) is
   begin
      Ada.Text_IO.Put_Line (Numbers.Element (Position)'Image); --  INTO: iterate
   end Show;
begin
   Values.Append (3); --  STEP: begin
   Values.Append (1);
   Sorting.Sort (Values);
   Known.Insert ((X => 1), 1);
   Known.Insert ((X => 2), 2);
   Values.Iterate (Show'Access);
   Ada.Text_IO.Put_Line (Ada.Strings.Fixed."*" (3, "ab"));
   if Integer (Known.Length) /= 2 then --  INTO: last
      raise Program_Error;
   end if;
end Library;
